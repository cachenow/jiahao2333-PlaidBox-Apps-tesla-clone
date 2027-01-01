//! Offline software MFi identity manager (MFi v3 P-256 ECDSA + MFi v2 RSA)
//! plus Sentry/USB drive scanner and temporary 5-minute LAN QR upload portal.

use std::fs;
use std::io;
use std::net::{IpAddr, SocketAddr};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Json};
use axum::routing::{get, post};
use base64::Engine as _;
use cars_mfi::{LocalMfiAuthenticationClient, MfiAuthenticator, MfiError};
use cms::cert::CertificateChoices;
use cms::cert::x509::Certificate;
use cms::cert::x509::der::Decode;
use cms::cert::x509::der::oid::db::rfc5911::ID_SIGNED_DATA;
use cms::cert::x509::der::oid::db::rfc5912::{ID_EC_PUBLIC_KEY, SECP_256_R_1};
use cms::content_info::ContentInfo;
use cms::signed_data::SignedData;
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature as P256Signature, VerifyingKey as P256VerifyingKey};
use parking_lot::{Mutex, RwLock};
use rsa::PrivateKey as RsaPrivateKey;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey as RsaSigningKey;
use rsa::pkcs8::DecodePrivateKey as RsaDecodePkcs8;
use rsa::signature::{SignatureEncoding, Signer};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};

const KEY_FILE: &str = "identity.pk8";
const CERT_FILE: &str = "certificate.p7b";
const PREFER_HW_FILE: &str = ".prefer_hardware";
const MAX_FILE_BYTES: usize = 32 * 1024;
pub const QR_PORTAL_PORT: u16 = 49531;

static HW_I2C_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, Serialize)]
pub struct MfiStatus {
    pub ready: bool,
    pub source: String,
    pub hardware_available: bool,
    pub hardware_device: Option<String>,
    pub key_type: String,
    pub cert_sha256: String,
    pub cert_bytes: usize,
    pub signatures_issued: usize,
    pub store_dir: String,
    pub error: Option<String>,
}

/// RSA MFi v2 fallback authenticator when a user imports an RSA identity.pk8.
struct RsaMfiAuthenticator {
    key: RsaPrivateKey,
    certificate: Vec<u8>,
    signatures: Arc<AtomicUsize>,
}

impl MfiAuthenticator for RsaMfiAuthenticator {
    fn protocol_major(&self) -> Result<u8, MfiError> {
        Ok(2)
    }

    fn read_certificate(&self, maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
        if self.certificate.len() > maximum_output_length {
            return Err(MfiError::InvalidData(format!(
                "certificate {} bytes exceeds max {}",
                self.certificate.len(),
                maximum_output_length
            )));
        }
        Ok(self.certificate.clone())
    }

    fn sign_challenge(&self, challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
        let sig_bytes = if challenge.len() == 20 {
            let sk = RsaSigningKey::<Sha1>::new(self.key.clone());
            sk.sign(challenge).to_bytes().to_vec()
        } else {
            let sk = RsaSigningKey::<Sha256>::new(self.key.clone());
            sk.sign(challenge).to_bytes().to_vec()
        };
        self.signatures.fetch_add(1, Ordering::Relaxed);
        Ok(sig_bytes)
    }
}

pub struct LoadedMfi {
    pub authenticator: Arc<dyn MfiAuthenticator>,
    pub source: String,
    pub hardware_device: Option<String>,
    pub key_type: String,
    pub cert_sha256: String,
    pub cert_bytes: usize,
    pub signatures: Arc<AtomicUsize>,
}

/// Half-duplex single-message I2C bus abstraction (never combines write+read into repeated-start,
/// matching AMD MP2 I2C controller + Apple MFi Auth 3.0 hardware requirements).
pub(crate) trait I2cHalfDuplexBus: Send + Sync {
    fn write(&self, addr_7bit: u8, data: &[u8]) -> Result<(), String>;
    fn read(&self, addr_7bit: u8, len: usize) -> Result<Vec<u8>, String>;
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct LinuxI2cMsg {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct LinuxI2cRdwrData {
    msgs: *mut LinuxI2cMsg,
    nmsgs: u32,
}

#[cfg(target_os = "linux")]
struct LinuxI2cDevBus {
    fd: Mutex<OwnedFd>,
}

#[cfg(target_os = "linux")]
impl LinuxI2cDevBus {
    const I2C_SLAVE: u16 = 0x0703;
    const I2C_RDWR: u16 = 0x0707;
    const I2C_M_RD: u16 = 0x0001;

    fn open(path: &Path, addr_7bit: u8) -> Result<Self, String> {
        let cpath = std::ffi::CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| format!("invalid i2c path {}", path.display()))?;
        let raw_fd = loop {
            let fd = unsafe {
                libc::open(
                    cpath.as_ptr(),
                    libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            if fd >= 0 {
                break fd;
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(format!("open {} failed: {err}", path.display()));
        };
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
            return Err(format!("fstat {} failed: {}", path.display(), io::Error::last_os_error()));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFCHR {
            return Err(format!("{} is not a character device", path.display()));
        }

        if unsafe { libc::flock(owned.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(format!(
                "flock {} failed (busy): {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }

        // Bind slave address with I2C_SLAVE (never I2C_SLAVE_FORCE) so kernel i2cdev_check_addr
        // rejects access with EBUSY if any kernel driver claims this chip.
        if unsafe {
            libc::ioctl(
                owned.as_raw_fd(),
                Self::I2C_SLAVE.into(),
                libc::c_ulong::from(addr_7bit),
            )
        } < 0
        {
            return Err(format!(
                "ioctl(I2C_SLAVE, 0x{addr_7bit:02x}) on {} failed: {}",
                path.display(),
                io::Error::last_os_error()
            ));
        }

        Ok(Self {
            fd: Mutex::new(owned),
        })
    }
}

#[cfg(target_os = "linux")]
impl I2cHalfDuplexBus for LinuxI2cDevBus {
    fn write(&self, addr_7bit: u8, data: &[u8]) -> Result<(), String> {
        if data.is_empty() || data.len() > usize::from(u16::MAX) {
            return Err("invalid i2c write length".to_owned());
        }
        let fd = self.fd.lock();
        let mut buf = data.to_vec();
        let mut msg = LinuxI2cMsg {
            addr: u16::from(addr_7bit),
            flags: 0,
            len: buf.len() as u16,
            buf: buf.as_mut_ptr(),
        };
        let mut req = LinuxI2cRdwrData {
            msgs: &raw mut msg,
            nmsgs: 1,
        };
        loop {
            let rc = unsafe { libc::ioctl(fd.as_raw_fd(), Self::I2C_RDWR.into(), &raw mut req) };
            if rc == 1 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(format!("i2c write addr=0x{addr_7bit:02x} len={} failed: {err}", buf.len()));
        }
    }

    fn read(&self, addr_7bit: u8, len: usize) -> Result<Vec<u8>, String> {
        if len == 0 || len > usize::from(u16::MAX) {
            return Err("invalid i2c read length".to_owned());
        }
        let fd = self.fd.lock();
        let mut buf = vec![0u8; len];
        let mut msg = LinuxI2cMsg {
            addr: u16::from(addr_7bit),
            flags: Self::I2C_M_RD,
            len: len as u16,
            buf: buf.as_mut_ptr(),
        };
        let mut req = LinuxI2cRdwrData {
            msgs: &raw mut msg,
            nmsgs: 1,
        };
        loop {
            let rc = unsafe { libc::ioctl(fd.as_raw_fd(), Self::I2C_RDWR.into(), &raw mut req) };
            if rc == 1 {
                return Ok(buf);
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(format!("i2c read addr=0x{addr_7bit:02x} len={len} failed: {err}"));
        }
    }
}

/// Safe I2C bus discovery for onboard Apple MFi coprocessors on Tesla AMD `infoz`.
/// Strictly whitelists ONLY `AMD MP2` I2C controllers (e.g. `AMD MP2 i2c bus 0` on `/dev/i2c-2`)
/// and never falls back to `Synopsys DesignWare` (Intel Atom MCU2 PMIC/A2B/codec), display
/// DDC/AUX (`AMDGPU DM`, `i915`, `gmbus`), host DRAM SMBus (`PIIX4`), or `/dev/i2c-usb-power`.
pub(crate) fn discover_safe_mfi_i2c_buses(
    sys_i2c_dir: &Path,
    dev_dir: &Path,
) -> Vec<(u32, PathBuf, String)> {
    let excluded_usb_power: Option<String> = fs::read_link(dev_dir.join("i2c-usb-power"))
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()));

    let mut buses: Vec<(u32, PathBuf, String)> = Vec::new();

    let Ok(rd) = fs::read_dir(sys_i2c_dir) else {
        return Vec::new();
    };
    for entry in rd.flatten() {
        let name_os = entry.file_name();
        let node_name = name_os.to_string_lossy();
        let Some(num_str) = node_name.strip_prefix("i2c-") else {
            continue;
        };
        let Ok(bus_num) = num_str.parse::<u32>() else {
            continue;
        };
        if bus_num > 15 {
            continue;
        }
        if excluded_usb_power.as_deref() == Some(node_name.as_ref()) {
            continue;
        }
        let dev_path = dev_dir.join(node_name.as_ref());
        if !dev_path.exists() {
            continue;
        }
        let adapter_name = fs::read_to_string(entry.path().join("name"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        if adapter_name.is_empty() {
            continue;
        }
        let lower = adapter_name.to_ascii_lowercase();
        if lower.starts_with("amd mp2") {
            buses.push((bus_num, dev_path, adapter_name));
        }
    }

    buses.sort_by_key(|(n, _, _)| *n);
    buses
}

pub(crate) fn is_i2c_addr_kernel_bound(sys_bus_devices_dir: &Path, bus_num: u32, addr: u8) -> bool {
    let drv_path = sys_bus_devices_dir
        .join(format!("{bus_num}-{addr:04x}"))
        .join("driver");
    drv_path.exists()
}

fn extract_p256_verifying_key_from_mfi_cert(cert_bytes: &[u8]) -> Result<P256VerifyingKey, String> {
    let cert: Certificate = if let Ok(c) = Certificate::from_der(cert_bytes) {
        c
    } else {
        let content = ContentInfo::from_der(cert_bytes)
            .map_err(|e| format!("PKCS#7 ContentInfo 解析失败: {e}"))?;
        if content.content_type != ID_SIGNED_DATA {
            return Err("MFi 证书不是 PKCS#7 SignedData".to_owned());
        }
        let sd: SignedData = content
            .content
            .decode_as()
            .map_err(|e| format!("PKCS#7 SignedData 解码失败: {e}"))?;
        let certs = sd
            .certificates
            .ok_or_else(|| "PKCS#7 证书链为空".to_owned())?;
        let mut found = None;
        for ch in certs.0.into_vec() {
            if let CertificateChoices::Certificate(c) = ch {
                found = Some(c);
                break;
            }
        }
        found.ok_or_else(|| "PKCS#7 中未找到 X.509 叶子证书".to_owned())?
    };

    let spki = cert.tbs_certificate.subject_public_key_info;
    if spki.algorithm.oid != ID_EC_PUBLIC_KEY {
        return Err("硬件 MFi 证书不是 EC 公钥".to_owned());
    }
    let curve = spki
        .algorithm
        .parameters
        .as_ref()
        .and_then(|p| p.decode_as().ok());
    if curve != Some(SECP_256_R_1) {
        return Err("硬件 MFi 证书不是 P-256 (prime256v1) 曲线".to_owned());
    }
    let sec1 = spki
        .subject_public_key
        .as_bytes()
        .ok_or_else(|| "硬件 MFi EC 公钥字节无效".to_owned())?;
    P256VerifyingKey::from_sec1_bytes(sec1).map_err(|e| format!("硬件 MFi P-256 公钥解析失败: {e}"))
}

pub(crate) struct OnboardI2cMfiAuthenticator<B: I2cHalfDuplexBus> {
    bus: B,
    addr_7bit: u8,
    protocol_major: u8,
    certificate: Vec<u8>,
    signatures: Arc<AtomicUsize>,
    retry_delay: Duration,
    short_settle_delay: Duration,
    auth_initial_delay: Duration,
    auth_poll_delay: Duration,
}

impl<B: I2cHalfDuplexBus + 'static> OnboardI2cMfiAuthenticator<B> {
    const REG_DEVICE_VERSION: u8 = 0x00;
    const REG_PROTOCOL_MAJOR: u8 = 0x02;
    const REG_ERROR_CODE: u8 = 0x05;
    const REG_AUTH_CTRL_STATUS: u8 = 0x10;
    const REG_RESPONSE_LEN: u8 = 0x11;
    const REG_RESPONSE_DATA: u8 = 0x12;
    const REG_CHALLENGE_LEN: u8 = 0x20;
    const REG_CHALLENGE_DATA: u8 = 0x21;
    const REG_CERT_LEN: u8 = 0x30;
    const REG_CERT_DATA_START: u8 = 0x31;
    const REG_SELF_TEST: u8 = 0x40;

    pub(crate) fn probe_and_init(
        bus: B,
        addr_7bit: u8,
        dev_label: String,
        fast_timing_for_test: bool,
    ) -> Result<LoadedMfi, String> {
        let retry_delay = if fast_timing_for_test {
            Duration::from_micros(50)
        } else {
            Duration::from_millis(3)
        };
        let short_settle_delay = if fast_timing_for_test {
            Duration::from_micros(20)
        } else {
            Duration::from_micros(500)
        };
        let auth_initial_delay = if fast_timing_for_test {
            Duration::from_micros(50)
        } else {
            Duration::from_millis(12)
        };
        let auth_poll_delay = if fast_timing_for_test {
            Duration::from_micros(50)
        } else {
            Duration::from_millis(6)
        };

        let _guard = HW_I2C_LOCK.lock();
        let dev_ver = Self::read_reg_raw(
            &bus,
            addr_7bit,
            Self::REG_DEVICE_VERSION,
            1,
            Duration::from_millis(250),
            retry_delay,
            short_settle_delay,
        )?[0];
        if matches!(dev_ver, 0x00 | 0xff) {
            return Err(format!("{dev_label}: 无效 device_version=0x{dev_ver:02x}"));
        }

        let proto_major = Self::read_reg_raw(
            &bus,
            addr_7bit,
            Self::REG_PROTOCOL_MAJOR,
            1,
            Duration::from_millis(400),
            retry_delay,
            short_settle_delay,
        )?[0];
        if proto_major != 2 && proto_major != 3 {
            return Err(format!("{dev_label}: 不支持的 MFi protocol_major={proto_major}"));
        }

        if proto_major == 3 {
            let self_test = Self::read_reg_raw(
                &bus,
                addr_7bit,
                Self::REG_SELF_TEST,
                1,
                Duration::from_millis(400),
                retry_delay,
                short_settle_delay,
            )?[0];
            if (self_test & 0xc0) != 0xc0 {
                return Err(format!(
                    "{dev_label}: MFi Auth 3.0 自检寄存器 0x40=0x{self_test:02x} 未就绪 (期望 0xc0)"
                ));
            }
        }

        // Clear any stale error latched in 0x05 before reading certificate metadata/pages
        let _ = Self::read_reg_raw(
            &bus,
            addr_7bit,
            Self::REG_ERROR_CODE,
            1,
            Duration::from_millis(200),
            retry_delay,
            short_settle_delay,
        );

        let len_bytes = Self::read_reg_raw(
            &bus,
            addr_7bit,
            Self::REG_CERT_LEN,
            2,
            Duration::from_millis(600),
            retry_delay,
            short_settle_delay,
        )?;
        let cert_len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
        let max_cert_len = if proto_major == 3 { 640 } else { 1920 };
        if !(128..=max_cert_len).contains(&cert_len) {
            return Err(format!(
                "{dev_label}: 证书长度异常 ({cert_len} bytes, 期望 128..={max_cert_len})"
            ));
        }

        // Always read certificate in 128-byte register pages (0x31..0x35 on Auth 3.0, <= 640B)
        // so neither Auth 3.0 page windows nor AMD MP2 I2C DMA boundaries are exceeded.
        let mut certificate = Vec::with_capacity(cert_len);
        let mut page_idx = 0u8;
        while certificate.len() < cert_len {
            let chunk = 128usize.min(cert_len - certificate.len());
            let reg = Self::REG_CERT_DATA_START.wrapping_add(page_idx);
            let part = Self::read_reg_raw(
                &bus,
                addr_7bit,
                reg,
                chunk,
                Duration::from_millis(1_200),
                retry_delay,
                short_settle_delay,
            )?;
            certificate.extend_from_slice(&part);
            page_idx = page_idx.wrapping_add(1);
        }

        let cert_err = Self::read_reg_raw(
            &bus,
            addr_7bit,
            Self::REG_ERROR_CODE,
            1,
            Duration::from_millis(300),
            retry_delay,
            short_settle_delay,
        )?[0];
        if cert_err != 0 {
            return Err(format!(
                "{dev_label}: 证书读取后错误寄存器 0x05=0x{cert_err:02x}"
            ));
        }

        let verifying_key = if proto_major == 3 {
            Some(extract_p256_verifying_key_from_mfi_cert(&certificate)?)
        } else {
            None
        };

        drop(_guard);

        let cert_sha256 = hex::encode(Sha256::digest(&certificate));
        let cert_bytes = certificate.len();
        let signatures = Arc::new(AtomicUsize::new(0));
        let auth = Arc::new(Self {
            bus,
            addr_7bit,
            protocol_major: proto_major,
            certificate,
            signatures: signatures.clone(),
            retry_delay,
            short_settle_delay,
            auth_initial_delay,
            auth_poll_delay,
        });

        // Live cryptographic challenge-response self-test on the physical chip before trusting it
        if let Some(vk) = verifying_key {
            let mut probe = [0u8; 32];
            probe[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            probe[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            let raw_sig = auth
                .sign_challenge_inner(&probe, false)
                .map_err(|e| format!("{dev_label}: 硬件 MFi 签名自检失败: {e}"))?;
            let sig = P256Signature::from_slice(&raw_sig)
                .map_err(|e| format!("{dev_label}: 硬件 MFi 签名格式异常 ({} bytes): {e}", raw_sig.len()))?;
            vk.verify_prehash(&probe, &sig)
                .map_err(|e| format!("{dev_label}: 硬件 MFi P-256 签名验签失败: {e}"))?;
        }

        let key_type = format!("板载硬件 MFi v{proto_major} ({dev_label})");
        Ok(LoadedMfi {
            authenticator: auth,
            source: "hardware_i2c".to_owned(),
            hardware_device: Some(dev_label),
            key_type,
            cert_sha256,
            cert_bytes,
            signatures,
        })
    }

    /// Strict two-phase half-duplex register read matching Apple Auth 3.0 silicon timing:
    /// Phase 1 retries `write(&[reg])` until ACKed (waking chip from sleep).
    /// Phase 2 NEVER re-sends `reg`; it retries ONLY `read(len)` until data is ready or deadline.
    fn read_reg_raw(
        bus: &B,
        addr_7bit: u8,
        reg: u8,
        len: usize,
        timeout: Duration,
        retry_delay: Duration,
        short_settle_delay: Duration,
    ) -> Result<Vec<u8>, String> {
        let started = Instant::now();
        let mut last_err = String::new();

        // Phase 1: select register address (retry on sleep NACK)
        let mut selected = false;
        while started.elapsed() < timeout {
            match bus.write(addr_7bit, &[reg]) {
                Ok(()) => {
                    selected = true;
                    break;
                }
                Err(e) => {
                    last_err = e;
                    thread::sleep(retry_delay);
                }
            }
        }
        if !selected {
            return Err(format!("选择硬件 MFi 寄存器 0x{reg:02x} 超时: {last_err}"));
        }

        thread::sleep(short_settle_delay);

        // Phase 2: read register payload (retry read ONLY; never re-select reg on pending-read NACK)
        while started.elapsed() < timeout {
            match bus.read(addr_7bit, len) {
                Ok(bytes) if bytes.len() == len => return Ok(bytes),
                Ok(bytes) => {
                    last_err = format!("reg 0x{reg:02x} returned {} bytes (expected {len})", bytes.len());
                }
                Err(e) => {
                    last_err = e;
                }
            }
            thread::sleep(retry_delay);
        }
        Err(format!("读取硬件 MFi 寄存器 0x{reg:02x} (len={len}) 超时: {last_err}"))
    }

    fn write_reg_raw(
        bus: &B,
        addr_7bit: u8,
        reg: u8,
        payload: &[u8],
        timeout: Duration,
        retry_delay: Duration,
    ) -> Result<(), String> {
        let mut buf = Vec::with_capacity(1 + payload.len());
        buf.push(reg);
        buf.extend_from_slice(payload);
        let started = Instant::now();
        let mut last_err = String::new();
        while started.elapsed() < timeout {
            match bus.write(addr_7bit, &buf) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = e;
                    thread::sleep(retry_delay);
                }
            }
        }
        Err(format!("写入硬件 MFi 寄存器 0x{reg:02x} 超时: {last_err}"))
    }

    fn sign_challenge_inner(&self, challenge: &[u8], count_sig: bool) -> Result<Vec<u8>, MfiError> {
        if self.protocol_major == 3 {
            if challenge.len() != 32 {
                return Err(MfiError::InvalidData(format!(
                    "hardware MFi v3 requires 32-byte digest, got {}",
                    challenge.len()
                )));
            }
        } else if challenge.is_empty() || challenge.len() > 128 {
            return Err(MfiError::InvalidData(format!(
                "invalid challenge length {}",
                challenge.len()
            )));
        }
        let _guard = HW_I2C_LOCK.lock();
        let io_timeout = Duration::from_millis(1_200);

        // Clear any prior latched error before writing challenge data
        let _ = Self::read_reg_raw(
            &self.bus,
            self.addr_7bit,
            Self::REG_ERROR_CODE,
            1,
            Duration::from_millis(200),
            self.retry_delay,
            self.short_settle_delay,
        );

        // Auth 3.0 removed 0x20 (fixed 32-byte digest); only write 0x20 on Auth 2.0
        if self.protocol_major == 2 {
            let len_be = (challenge.len() as u16).to_be_bytes();
            Self::write_reg_raw(
                &self.bus,
                self.addr_7bit,
                Self::REG_CHALLENGE_LEN,
                &len_be,
                io_timeout,
                self.retry_delay,
            )
            .map_err(MfiError::InvalidData)?;
        }
        Self::write_reg_raw(
            &self.bus,
            self.addr_7bit,
            Self::REG_CHALLENGE_DATA,
            challenge,
            io_timeout,
            self.retry_delay,
        )
        .map_err(MfiError::InvalidData)?;
        Self::write_reg_raw(
            &self.bus,
            self.addr_7bit,
            Self::REG_AUTH_CTRL_STATUS,
            &[0x01],
            io_timeout,
            self.retry_delay,
        )
        .map_err(MfiError::InvalidData)?;

        thread::sleep(self.auth_initial_delay);
        let started = Instant::now();
        let auth_timeout = Duration::from_millis(3_000);
        loop {
            match Self::read_reg_raw(
                &self.bus,
                self.addr_7bit,
                Self::REG_AUTH_CTRL_STATUS,
                1,
                Duration::from_millis(250),
                self.retry_delay,
                self.short_settle_delay,
            ) {
                Ok(b) => {
                    let st = b[0];
                    let proc_res = st & 0x70;
                    if (st & 0x80) != 0 || (proc_res != 0x00 && proc_res != 0x10) {
                        let err_code = Self::read_reg_raw(
                            &self.bus,
                            self.addr_7bit,
                            Self::REG_ERROR_CODE,
                            1,
                            Duration::from_millis(150),
                            self.retry_delay,
                            self.short_settle_delay,
                        )
                        .ok()
                        .and_then(|v| v.first().copied());
                        return Err(MfiError::AuthenticationFailed { error_code: err_code });
                    }
                    if proc_res == 0x10 {
                        break;
                    }
                }
                Err(_) => {}
            }
            if started.elapsed() >= auth_timeout {
                let err_code = Self::read_reg_raw(
                    &self.bus,
                    self.addr_7bit,
                    Self::REG_ERROR_CODE,
                    1,
                    Duration::from_millis(150),
                    self.retry_delay,
                    self.short_settle_delay,
                )
                .ok()
                .and_then(|v| v.first().copied());
                return Err(MfiError::AuthenticationFailed { error_code: err_code });
            }
            thread::sleep(self.auth_poll_delay);
        }

        let rlen_b = Self::read_reg_raw(
            &self.bus,
            self.addr_7bit,
            Self::REG_RESPONSE_LEN,
            2,
            io_timeout,
            self.retry_delay,
            self.short_settle_delay,
        )
        .map_err(MfiError::InvalidData)?;
        let sig_len = usize::from(u16::from_be_bytes([rlen_b[0], rlen_b[1]]));
        let max_sig_len = if self.protocol_major == 3 { 128 } else { 512 };
        if !(1..=max_sig_len).contains(&sig_len) {
            return Err(MfiError::InvalidData(format!(
                "invalid hardware MFi signature length {sig_len}"
            )));
        }

        let mut sig = Self::read_reg_raw(
            &self.bus,
            self.addr_7bit,
            Self::REG_RESPONSE_DATA,
            sig_len,
            io_timeout,
            self.retry_delay,
            self.short_settle_delay,
        )
        .map_err(MfiError::InvalidData)?;

        let post_err = Self::read_reg_raw(
            &self.bus,
            self.addr_7bit,
            Self::REG_ERROR_CODE,
            1,
            Duration::from_millis(250),
            self.retry_delay,
            self.short_settle_delay,
        )
        .map_err(MfiError::InvalidData)?[0];
        if post_err != 0 {
            return Err(MfiError::AuthenticationFailed {
                error_code: Some(post_err),
            });
        }

        // Normalize DER ECDSA signature to raw 64-byte r||s if an Auth 3.0 chip returns DER
        if self.protocol_major == 3 && sig.len() != 64 {
            if let Ok(parsed) = P256Signature::from_der(&sig) {
                sig = parsed.to_bytes().to_vec();
            }
        }
        if count_sig {
            self.signatures.fetch_add(1, Ordering::Relaxed);
        }
        Ok(sig)
    }
}

impl<B: I2cHalfDuplexBus + 'static> MfiAuthenticator for OnboardI2cMfiAuthenticator<B> {
    fn protocol_major(&self) -> Result<u8, MfiError> {
        Ok(self.protocol_major)
    }

    fn read_certificate(&self, maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
        if self.certificate.len() > maximum_output_length {
            return Err(MfiError::InvalidData(format!(
                "hardware certificate {} bytes exceeds max {}",
                self.certificate.len(),
                maximum_output_length
            )));
        }
        Ok(self.certificate.clone())
    }

    fn sign_challenge(&self, challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
        self.sign_challenge_inner(challenge, true)
    }
}

#[cfg(target_os = "linux")]
pub fn probe_onboard_hardware_mfi() -> Result<LoadedMfi, String> {
    const MFI_ONBOARD_ADDR: u8 = 0x10;
    if let Ok(dev_override) = std::env::var("CARPLAY_MFI_I2C_DEV_OVERRIDE") {
        let p = PathBuf::from(dev_override.trim());
        if p.exists() {
            let bus = LinuxI2cDevBus::open(&p, MFI_ONBOARD_ADDR)?;
            let label = format!("{} @ 0x{MFI_ONBOARD_ADDR:02x}", p.display());
            return OnboardI2cMfiAuthenticator::probe_and_init(bus, MFI_ONBOARD_ADDR, label, false);
        }
    }

    let vendor = fs::read_to_string("/sys/class/dmi/id/sys_vendor")
        .unwrap_or_default();
    if vendor.trim() != "Tesla" {
        return Err("非 Tesla 车机 DMI 平台，跳过板载 I2C MFi 探测".to_owned());
    }

    let buses = discover_safe_mfi_i2c_buses(Path::new("/sys/class/i2c-dev"), Path::new("/dev"));
    if buses.is_empty() {
        return Err("未发现 AMD MP2 板载 I2C 总线（Intel Atom 等无板载芯片平台请导入离线证书）".to_owned());
    }
    let sys_bus_devs = Path::new("/sys/bus/i2c/devices");
    let mut last_err = "未在 AMD MP2 板载 I2C 总线 (0x10) 检测到 Apple MFi 协处理器".to_owned();
    for (bus_num, dev_path, adapter_name) in buses {
        if is_i2c_addr_kernel_bound(sys_bus_devs, bus_num, MFI_ONBOARD_ADDR) {
            continue;
        }
        let Ok(bus) = LinuxI2cDevBus::open(&dev_path, MFI_ONBOARD_ADDR) else {
            continue;
        };
        let label = format!("{} @ 0x{MFI_ONBOARD_ADDR:02x}", dev_path.display());
        match OnboardI2cMfiAuthenticator::probe_and_init(bus, MFI_ONBOARD_ADDR, label.clone(), false) {
            Ok(loaded) => {
                tracing::info!(
                    "[mfi_store] Detected onboard hardware MFi chip: {} (adapter={}, cert={}B)",
                    label,
                    adapter_name,
                    loaded.cert_bytes
                );
                return Ok(loaded);
            }
            Err(e) => {
                last_err = e;
            }
        }
    }
    Err(last_err)
}

#[cfg(not(target_os = "linux"))]
pub fn probe_onboard_hardware_mfi() -> Result<LoadedMfi, String> {
    Err("非 Linux 平台不支持板载 I2C MFi 探测".to_owned())
}

pub fn load_mfi_bytes(key_bytes: &[u8], cert_bytes: &[u8]) -> Result<LoadedMfi, String> {
    if key_bytes.is_empty() || key_bytes.len() > MAX_FILE_BYTES {
        return Err(format!("identity.pk8 大小异常 ({} bytes)", key_bytes.len()));
    }
    if cert_bytes.is_empty() || cert_bytes.len() > MAX_FILE_BYTES {
        return Err(format!("certificate.p7b 大小异常 ({} bytes)", cert_bytes.len()));
    }

    let cert_sha256 = hex::encode(Sha256::digest(cert_bytes));
    let signatures = Arc::new(AtomicUsize::new(0));

    // 1. Primary path: MFi v3 ECDSA P-256 via cars-mfi (includes strict cert/key pair cryptographic check!)
    let sig_counter = signatures.clone();
    match LocalMfiAuthenticationClient::load(
        key_bytes,
        cert_bytes,
        Arc::new(move |_| {
            sig_counter.fetch_add(1, Ordering::Relaxed);
        }),
    ) {
        Ok(client) => {
            return Ok(LoadedMfi {
                authenticator: Arc::new(client),
                source: "offline_files".to_owned(),
                hardware_device: None,
                key_type: "ECDSA P-256 (MFi v3)".to_owned(),
                cert_sha256,
                cert_bytes: cert_bytes.len(),
                signatures,
            });
        }
        Err(p256_err) => {
            // 2. Fallback path: MFi v2 RSA (PKCS#8 DER/PEM or PKCS#1 DER/PEM)
            let rsa_key = parse_rsa_key(key_bytes);
            if let Ok(key) = rsa_key {
                let auth = Arc::new(RsaMfiAuthenticator {
                    key,
                    certificate: cert_bytes.to_vec(),
                    signatures: signatures.clone(),
                });
                // Self-check signing
                let probe = [0x42u8; 32];
                auth.sign_challenge(&probe)
                    .map_err(|e| format!("RSA 签名自检失败: {e}"))?;
                return Ok(LoadedMfi {
                    authenticator: auth,
                    source: "offline_files".to_owned(),
                    hardware_device: None,
                    key_type: "RSA (MFi v2)".to_owned(),
                    cert_sha256,
                    cert_bytes: cert_bytes.len(),
                    signatures,
                });
            }
            Err(format!("MFi 证书或私钥校验失败: {p256_err}"))
        }
    }
}

fn parse_rsa_key(bytes: &[u8]) -> Result<RsaPrivateKey, String> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        if let Ok(k) = RsaPrivateKey::from_pkcs8_pem(text) {
            return Ok(k);
        }
        if let Ok(k) = RsaPrivateKey::from_pkcs1_pem(text) {
            return Ok(k);
        }
    }
    if let Ok(k) = RsaPrivateKey::from_pkcs8_der(bytes) {
        return Ok(k);
    }
    if let Ok(k) = RsaPrivateKey::from_pkcs1_der(bytes) {
        return Ok(k);
    }
    Err("not a valid RSA key".to_owned())
}

pub struct MfiStore {
    dir: PathBuf,
    loaded: RwLock<Option<Arc<LoadedMfi>>>,
    hardware: RwLock<Option<Arc<LoadedMfi>>>,
    last_error: RwLock<Option<String>>,
    on_reload: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    qr_portal: Mutex<Option<QrPortalHandle>>,
}

struct QrPortalHandle {
    token: String,
    expires_at: Instant,
    abort: tokio::task::AbortHandle,
}

#[derive(Clone, Debug, Serialize)]
pub struct QrPortalStatus {
    pub active: bool,
    pub port: u16,
    pub urls: Vec<String>,
    pub remaining_secs: u64,
}

impl MfiStore {
    pub fn new(dir: PathBuf) -> Arc<Self> {
        let _ = fs::create_dir_all(&dir);
        let hw = probe_onboard_hardware_mfi().ok().map(Arc::new);
        let store = Arc::new(Self {
            dir,
            loaded: RwLock::new(None),
            hardware: RwLock::new(hw),
            last_error: RwLock::new(None),
            on_reload: RwLock::new(None),
            qr_portal: Mutex::new(None),
        });
        let _ = store.reload_from_disk();
        store
    }

    pub fn set_on_reload(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.on_reload.write() = Some(cb);
    }

    pub fn authenticator(&self) -> Option<Arc<dyn MfiAuthenticator>> {
        self.loaded.read().as_ref().map(|m| m.authenticator.clone())
    }

    pub fn status(&self) -> MfiStatus {
        let dir_s = self.dir.display().to_string();
        let hw_guard = self.hardware.read();
        let hw_avail = hw_guard.is_some();
        let hw_dev = hw_guard.as_ref().and_then(|h| h.hardware_device.clone());
        drop(hw_guard);

        if let Some(m) = self.loaded.read().as_ref() {
            MfiStatus {
                ready: true,
                source: m.source.clone(),
                hardware_available: hw_avail || m.source == "hardware_i2c",
                hardware_device: m.hardware_device.clone().or(hw_dev),
                key_type: m.key_type.clone(),
                cert_sha256: m.cert_sha256[..16.min(m.cert_sha256.len())].to_owned(),
                cert_bytes: m.cert_bytes,
                signatures_issued: m.signatures.load(Ordering::Relaxed),
                store_dir: dir_s,
                error: None,
            }
        } else {
            MfiStatus {
                ready: false,
                source: "none".to_owned(),
                hardware_available: hw_avail,
                hardware_device: hw_dev,
                key_type: "未导入".to_owned(),
                cert_sha256: String::new(),
                cert_bytes: 0,
                signatures_issued: 0,
                store_dir: dir_s,
                error: self.last_error.read().clone(),
            }
        }
    }

    fn ensure_hardware_cached(&self) -> Result<Arc<LoadedMfi>, String> {
        if let Some(hw) = self.hardware.read().as_ref() {
            return Ok(hw.clone());
        }
        let fresh = Arc::new(probe_onboard_hardware_mfi()?);
        *self.hardware.write() = Some(fresh.clone());
        Ok(fresh)
    }

    pub fn reload_from_disk(&self) -> Result<MfiStatus, String> {
        let key_path = self.dir.join(KEY_FILE);
        let cert_path = self.dir.join(CERT_FILE);
        let prefer_hw = self.dir.join(PREFER_HW_FILE).exists();

        if !prefer_hw && key_path.exists() && cert_path.exists() {
            let key_bytes = fs::read(&key_path).map_err(|e| format!("读取私钥失败: {e}"))?;
            let cert_bytes = fs::read(&cert_path).map_err(|e| format!("读取证书失败: {e}"))?;
            match load_mfi_bytes(&key_bytes, &cert_bytes) {
                Ok(loaded) => {
                    *self.loaded.write() = Some(Arc::new(loaded));
                    *self.last_error.write() = None;
                    return Ok(self.status());
                }
                Err(file_err) => {
                    if let Ok(hw) = self.ensure_hardware_cached() {
                        *self.loaded.write() = Some(hw);
                        *self.last_error.write() = None;
                        return Ok(self.status());
                    }
                    *self.loaded.write() = None;
                    *self.last_error.write() = Some(file_err.clone());
                    return Err(file_err);
                }
            }
        }

        if let Ok(hw) = self.ensure_hardware_cached() {
            *self.loaded.write() = Some(hw);
            *self.last_error.write() = None;
            return Ok(self.status());
        }

        // If `.prefer_hardware` was set but the I2C chip transiently failed on cold boot,
        // gracefully fall back to valid offline files on disk (keeping `.prefer_hardware` intact).
        if prefer_hw && key_path.exists() && cert_path.exists() {
            if let (Ok(key_bytes), Ok(cert_bytes)) = (fs::read(&key_path), fs::read(&cert_path)) {
                if let Ok(loaded) = load_mfi_bytes(&key_bytes, &cert_bytes) {
                    *self.loaded.write() = Some(Arc::new(loaded));
                    *self.last_error.write() = None;
                    return Ok(self.status());
                }
            }
        }

        *self.loaded.write() = None;
        *self.last_error.write() = Some(format!(
            "未检测到板载硬件 MFi 芯片，且尚未导入 {KEY_FILE} 与 {CERT_FILE}（可点击「扫描 U 盘」或「手机扫码上传」）"
        ));
        Err("missing mfi files and no onboard hardware mfi".to_owned())
    }

    pub fn activate_hardware_mfi(&self) -> Result<MfiStatus, String> {
        let hw = self.ensure_hardware_cached()?;
        let _ = fs::create_dir_all(&self.dir);
        let _ = fs::write(self.dir.join(PREFER_HW_FILE), b"1\n");
        *self.loaded.write() = Some(hw);
        *self.last_error.write() = None;
        if let Some(cb) = self.on_reload.read().clone() {
            cb();
        }
        Ok(self.status())
    }

    pub fn import_bytes(&self, key_bytes: &[u8], cert_bytes: &[u8]) -> Result<MfiStatus, String> {
        let loaded = load_mfi_bytes(key_bytes, cert_bytes)?;
        fs::create_dir_all(&self.dir).map_err(|e| format!("创建证书目录失败: {e}"))?;
        let _ = fs::remove_file(self.dir.join(PREFER_HW_FILE));
        write_atomic_secure(&self.dir.join(KEY_FILE), key_bytes, 0o600)
            .map_err(|e| format!("保存 {KEY_FILE} 失败: {e}"))?;
        write_atomic_secure(&self.dir.join(CERT_FILE), cert_bytes, 0o644)
            .map_err(|e| format!("保存 {CERT_FILE} 失败: {e}"))?;

        *self.loaded.write() = Some(Arc::new(loaded));
        *self.last_error.write() = None;

        if let Some(cb) = self.on_reload.read().clone() {
            cb();
        }
        Ok(self.status())
    }

    /// Scans mounted Tesla USB paths (`/mnt/usb`, `/mnt/media`, `/media`, `/run/media`, plus `/proc/mounts` USB mounts)
    /// up to depth 3 for `identity.pk8` + `certificate.p7b` and imports the first valid pair.
    pub fn scan_usb_and_import(&self) -> Result<(String, MfiStatus), String> {
        let usb_mounts = discover_usb_mounts();
        let mut scan_roots: Vec<PathBuf> = usb_mounts.iter().map(|(_, p)| p.clone()).collect();
        for extra in ["/mnt/usb", "/mnt/media", "/mnt/lightshow", "/media", "/run/media", "/mnt"] {
            let pb = PathBuf::from(extra);
            if pb.is_dir() && !scan_roots.iter().any(|x| x == &pb) {
                scan_roots.push(pb);
            }
        }
        let mut candidates: Vec<(PathBuf, PathBuf)> = Vec::new();
        for p in &scan_roots {
            collect_mfi_dirs(p, 0, 3, &mut candidates);
        }
        if candidates.is_empty() {
            if let Some((_, first_usb)) = usb_mounts.first() {
                return Err(format!(
                    "未在手套箱 U 盘 ({}) 找到 identity.pk8 与 certificate.p7b（请放到 U 盘根目录或 offline-mfi/ 文件夹）",
                    first_usb.display()
                ));
            }
            return Err("未检测到已挂载的手套箱 U 盘 (/mnt/usb 或 /media)，请确认 U 盘已插入或改用「手机扫码上传」".to_owned());
        }
        let mut last_err = String::new();
        for (k, c) in candidates {
            let Ok(kb) = fs::read(&k) else { continue };
            let Ok(cb) = fs::read(&c) else { continue };
            match self.import_bytes(&kb, &cb) {
                Ok(st) => {
                    let src = k.parent().map(|d| d.display().to_string()).unwrap_or_default();
                    return Ok((src, st));
                }
                Err(e) => last_err = format!("{}: {e}", k.display()),
            }
        }
        Err(format!("找到文件但校验未通过: {last_err}"))
    }

    pub fn qr_portal_status(&self) -> QrPortalStatus {
        let mut guard = self.qr_portal.lock();
        if let Some(h) = guard.as_ref() {
            let now = Instant::now();
            if now >= h.expires_at {
                h.abort.abort();
                *guard = None;
                set_qr_firewall(false);
            } else {
                let rem = h.expires_at.saturating_duration_since(now).as_secs();
                let urls = discover_lan_urls(QR_PORTAL_PORT, &h.token);
                return QrPortalStatus {
                    active: true,
                    port: QR_PORTAL_PORT,
                    urls,
                    remaining_secs: rem,
                };
            }
        }
        QrPortalStatus {
            active: false,
            port: QR_PORTAL_PORT,
            urls: Vec::new(),
            remaining_secs: 0,
        }
    }

    pub fn stop_qr_portal(&self) -> QrPortalStatus {
        if let Some(h) = self.qr_portal.lock().take() {
            h.abort.abort();
        }
        set_qr_firewall(false);
        self.qr_portal_status()
    }

    pub async fn start_qr_portal(self: &Arc<Self>) -> Result<QrPortalStatus, String> {
        if let Some(h) = self.qr_portal.lock().take() {
            h.abort.abort();
        }
        let token = uuid::Uuid::new_v4().simple().to_string()[..16].to_owned();
        let addr = SocketAddr::from(([0, 0, 0, 0], QR_PORTAL_PORT));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| format!("启动扫码上传端口 :{QR_PORTAL_PORT} 失败: {e}"))?;
        let _ = tokio::task::spawn_blocking(|| set_qr_firewall(true)).await;

        let state = QrAppState {
            store: self.clone(),
            token: token.clone(),
        };
        let app = Router::new()
            .route("/setup", get(qr_setup_page))
            .route("/upload", post(qr_upload_handler))
            .with_state(state);

        let store_weak = Arc::downgrade(self);
        let handle = tokio::spawn(async move {
            let server = axum::serve(listener, app);
            tokio::select! {
                _ = server => {}
                _ = tokio::time::sleep(Duration::from_secs(300)) => {
                    if let Some(s) = store_weak.upgrade() {
                        s.qr_portal.lock().take();
                    }
                }
            }
            let _ = tokio::task::spawn_blocking(|| set_qr_firewall(false)).await;
        });

        *self.qr_portal.lock() = Some(QrPortalHandle {
            token,
            expires_at: Instant::now() + Duration::from_secs(300),
            abort: handle.abort_handle(),
        });
        Ok(self.qr_portal_status())
    }

    pub fn list_local_fs(raw_path: Option<&str>) -> Result<serde_json::Value, String> {
        let mut quick_roots = Vec::new();
        let mut seen_canon: Vec<PathBuf> = Vec::new();
        let mut default_dir: Option<PathBuf> = None;

        for (label, pb) in discover_usb_mounts() {
            if let Ok(c) = fs::canonicalize(&pb) {
                if !seen_canon.contains(&c) {
                    if default_dir.is_none() {
                        default_dir = Some(c.clone());
                    }
                    seen_canon.push(c);
                    quick_roots.push(serde_json::json!({ "label": label, "path": pb.display().to_string() }));
                }
            }
        }

        let static_defs: [(&str, &str); 4] = [
            ("挂载目录 (/mnt)", "/mnt"),
            ("持久化区 (/opt/games/usr)", "/opt/games/usr"),
            ("应用数据 (/opt/games/var)", "/opt/games/var"),
            ("临时目录 (/tmp)", "/tmp"),
        ];
        for (label, p) in static_defs {
            let pb = PathBuf::from(p);
            if pb.is_dir() {
                if let Ok(c) = fs::canonicalize(&pb) {
                    if !seen_canon.contains(&c) {
                        if default_dir.is_none() {
                            default_dir = Some(c.clone());
                        }
                        seen_canon.push(c);
                        quick_roots.push(serde_json::json!({ "label": label, "path": p }));
                    }
                }
            }
        }
        let target = match raw_path.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => PathBuf::from(s),
            None => default_dir.unwrap_or_else(|| PathBuf::from("/tmp")),
        };
        let canon = fs::canonicalize(&target).map_err(|e| format!("无法访问目录 {}: {e}", target.display()))?;
        if !is_allowed_local_path(&canon) {
            return Err("安全限制：仅允许浏览 U 盘 (/media, /mnt)、/opt/games、/home 与 /tmp 目录".to_owned());
        }
        if !canon.is_dir() {
            return Err(format!("{} 不是目录", canon.display()));
        }

        let parent_path = canon
            .parent()
            .filter(|p| is_allowed_local_path(p))
            .map(|p| p.display().to_string());

        let auto_key = canon.join(KEY_FILE);
        let auto_cert = canon.join(CERT_FILE);
        let auto_pair = auto_key.is_file() && auto_cert.is_file();

        let mut dirs: Vec<serde_json::Value> = Vec::new();
        let mut files: Vec<serde_json::Value> = Vec::new();
        let rd = fs::read_dir(&canon).map_err(|e| format!("读取目录失败: {e}"))?;
        for entry in rd.flatten() {
            let p = entry.path();
            let Some(name) = p.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                dirs.push(serde_json::json!({
                    "name": name,
                    "path": p.display().to_string(),
                    "is_dir": true,
                    "size": 0,
                }));
            } else if meta.is_file() {
                let sz = meta.len();
                let lower = name.to_ascii_lowercase();
                let is_cert_ext = lower.ends_with(".pk8")
                    || lower.ends_with(".p7b")
                    || lower.ends_with(".der")
                    || lower.ends_with(".pem")
                    || lower.ends_with(".key")
                    || lower.ends_with(".cer")
                    || lower.ends_with(".crt")
                    || lower.ends_with(".p7c");
                if is_cert_ext || sz <= 65536 {
                    files.push(serde_json::json!({
                        "name": name,
                        "path": p.display().to_string(),
                        "is_dir": false,
                        "size": sz,
                        "is_cert_hint": is_cert_ext,
                    }));
                }
            }
        }
        dirs.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        files.sort_by(|a, b| {
            let ah = a["is_cert_hint"].as_bool().unwrap_or(false);
            let bh = b["is_cert_hint"].as_bool().unwrap_or(false);
            bh.cmp(&ah).then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
        });
        dirs.truncate(120);
        files.truncate(120);
        dirs.extend(files);

        Ok(serde_json::json!({
            "ok": true,
            "current_path": canon.display().to_string(),
            "parent_path": parent_path,
            "quick_roots": quick_roots,
            "auto_pair": auto_pair,
            "auto_key_path": if auto_pair { Some(auto_key.display().to_string()) } else { None },
            "auto_cert_path": if auto_pair { Some(auto_cert.display().to_string()) } else { None },
            "entries": dirs,
        }))
    }

    pub fn import_from_paths(&self, key_path: &str, cert_path: &str) -> Result<MfiStatus, String> {
        let kp = fs::canonicalize(key_path.trim()).map_err(|e| format!("无法找到私钥文件 {key_path}: {e}"))?;
        let cp = fs::canonicalize(cert_path.trim()).map_err(|e| format!("无法找到证书文件 {cert_path}: {e}"))?;
        if !is_allowed_local_path(&kp) || !is_allowed_local_path(&cp) {
            return Err("安全限制：仅允许从 /media、/mnt、/opt/games、/home 或 /tmp 导入证书".to_owned());
        }
        if !kp.is_file() || !cp.is_file() {
            return Err("所选路径必须是普通文件".to_owned());
        }
        let klen = fs::metadata(&kp).map_err(|e| format!("读取私钥属性失败: {e}"))?.len();
        let clen = fs::metadata(&cp).map_err(|e| format!("读取证书属性失败: {e}"))?.len();
        if klen == 0 || klen > MAX_FILE_BYTES as u64 {
            return Err(format!("私钥文件大小异常 ({klen} bytes)"));
        }
        if clen == 0 || clen > MAX_FILE_BYTES as u64 {
            return Err(format!("证书文件大小异常 ({clen} bytes)"));
        }
        let kb = fs::read(&kp).map_err(|e| format!("读取私钥失败: {e}"))?;
        let cb = fs::read(&cp).map_err(|e| format!("读取证书失败: {e}"))?;
        self.import_bytes(&kb, &cb)
    }
}

fn discover_usb_mounts() -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut push_unique = |label: String, pb: PathBuf| {
        if !pb.is_dir() {
            return;
        }
        let Ok(c) = fs::canonicalize(&pb) else { return };
        if seen.contains(&c) {
            return;
        }
        seen.push(c);
        out.push((label, pb));
    };

    if let Ok(mounts) = fs::read_to_string("/proc/mounts") {
        for line in mounts.lines() {
            let mut cols = line.split_whitespace();
            let (Some(dev), Some(mp), Some(fstype)) = (cols.next(), cols.next(), cols.next()) else {
                continue;
            };
            let is_usb_mp = mp.starts_with("/mnt/") || mp.starts_with("/media/") || mp.starts_with("/run/media/");
            if !is_usb_mp || mp.contains("dashcam-ecryptfs") {
                continue;
            }
            let is_usb_dev = dev.starts_with("/dev/sd")
                || fstype.eq_ignore_ascii_case("exfat")
                || fstype.eq_ignore_ascii_case("vfat")
                || fstype.eq_ignore_ascii_case("ntfs")
                || fstype.eq_ignore_ascii_case("ntfs3");
            if is_usb_dev {
                let label = if mp == "/mnt/usb" {
                    "手套箱 U 盘 (/mnt/usb)".to_owned()
                } else if mp.starts_with("/mnt/media") {
                    format!("媒体 U 盘 ({mp})")
                } else {
                    format!("U 盘 ({mp})")
                };
                push_unique(label, PathBuf::from(mp));
            }
        }
    }

    for (label, p) in [
        ("手套箱 U 盘 (/mnt/usb)", "/mnt/usb"),
        ("媒体 U 盘 (/mnt/media)", "/mnt/media"),
        ("灯光秀 U 盘 (/mnt/lightshow)", "/mnt/lightshow"),
        ("U 盘 (/media)", "/media"),
        ("外设 (/run/media)", "/run/media"),
    ] {
        push_unique(label.to_owned(), PathBuf::from(p));
    }
    out
}

fn is_allowed_local_path(p: &Path) -> bool {
    const ROOTS: [&str; 6] = ["/media", "/mnt", "/run/media", "/opt/games", "/tmp", "/home"];
    ROOTS.iter().any(|r| p.starts_with(Path::new(r)))
}

fn set_qr_firewall(open: bool) {
    let port_s = QR_PORTAL_PORT.to_string();
    for _ in 0..4 {
        let ok = std::process::Command::new("iptables")
            .args(["-w", "2", "-D", "INPUT", "-p", "tcp", "--dport", &port_s, "-j", "ACCEPT"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            break;
        }
    }
    if open {
        let _ = std::process::Command::new("iptables")
            .args(["-w", "2", "-I", "INPUT", "1", "-p", "tcp", "--dport", &port_s, "-j", "ACCEPT"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

fn collect_mfi_dirs(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<(PathBuf, PathBuf)>) {
    let k = dir.join(KEY_FILE);
    let c = dir.join(CERT_FILE);
    if k.is_file() && c.is_file() {
        out.push((k, c));
    }
    if depth >= max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                if name.starts_with('.')
                    || name == "TeslaCam"
                    || name == "SavedClips"
                    || name == "SentryClips"
                    || name == "RecentClips"
                    || name == "TeslaTrackMode"
                    || name == "dashcam-ecryptfs"
                {
                    continue;
                }
            }
            collect_mfi_dirs(&p, depth + 1, max_depth, out);
        }
    }
}

fn write_atomic_secure(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, data)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn discover_lan_urls(port: u16, token: &str) -> Vec<String> {
    let mut scored: Vec<(u8, String)> = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            let name = iface.name.to_ascii_lowercase();
            // Skip cellular modem & docker/internal bridge interfaces unreachable from phone LAN
            if name.starts_with("rmnet")
                || name.starts_with("wwan")
                || name.starts_with("ccmni")
                || name.starts_with("docker")
                || name.starts_with("veth")
            {
                continue;
            }
            if let IpAddr::V4(v4) = iface.ip() {
                if v4.is_link_local() {
                    continue;
                }
                let oct = v4.octets();
                // Skip Tesla internal APE/Gateway Ethernet subnets (192.168.90.x - 192.168.93.x)
                if oct[0] == 192 && oct[1] == 168 && (90..=93).contains(&oct[2]) {
                    continue;
                }
                let prio: u8 = if name.starts_with("wlan") || name.starts_with("wl") {
                    0
                } else if name.starts_with("zt") || name.starts_with("tailscale") {
                    1
                } else if name.starts_with("eth") || name.starts_with("en") {
                    2
                } else {
                    3
                };
                scored.push((prio, format!("http://{v4}:{port}/setup?t={token}")));
            }
        }
    }
    scored.sort();
    scored.dedup_by(|a, b| a.1 == b.1);
    let mut urls: Vec<String> = scored.into_iter().map(|(_, u)| u).collect();
    if urls.is_empty() {
        urls.push(format!("http://127.0.0.1:{port}/setup?t={token}"));
    }
    urls
}

#[derive(Clone)]
struct QrAppState {
    store: Arc<MfiStore>,
    token: String,
}

#[derive(Deserialize)]
struct TokenQuery {
    t: Option<String>,
}

#[derive(Deserialize)]
pub struct UploadMfiPayload {
    pub identity_b64: String,
    pub certificate_b64: String,
    pub token: Option<String>,
}

async fn qr_setup_page(State(st): State<QrAppState>, Query(q): Query<TokenQuery>) -> impl IntoResponse {
    if q.t.as_deref() != Some(st.token.as_str()) {
        return (StatusCode::FORBIDDEN, Html("<h3>链接已过期或无效，请在车机上重新点击扫码上传。</h3>".to_owned()));
    }
    let tok = &st.token;
    let html = format!(
        r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>PlaidBox CarPlay · 上传离线 MFi 证书</title>
<style>body{{margin:0;padding:24px;background:#0a0f1c;color:#f1f5f9;font-family:-apple-system,BlinkMacSystemFont,sans-serif}}
.card{{max-width:460px;margin:0 auto;background:#111827;border:1px solid #1f2937;border-radius:18px;padding:22px}}
h2{{margin:0 0 8px;font-size:20px}}p{{color:#94a3b8;font-size:14px;line-height:1.5}}
label{{display:block;margin:16px 0 6px;font-weight:600;font-size:14px}}
input[type=file]{{width:100%;padding:12px;background:#0f172a;border:1px dashed #334155;border-radius:12px;color:#e2e8f0;box-sizing:border-box}}
button{{margin-top:20px;width:100%;padding:14px;border:0;border-radius:12px;background:#10b981;color:#fff;font-size:16px;font-weight:700}}
#msg{{margin-top:14px;font-size:14px;white-space:pre-wrap}}</style></head>
<body><div class="card"><h2>PlaidBox CarPlay 离线 MFi 投送</h2>
<p>直接从手机「文件」选择 <code>identity.pk8</code> 与 <code>certificate.p7b</code>，将通过局域网加密校验后直接存入车机本地持久化目录。</p>
<label>1. 私钥文件 (identity.pk8)</label><input id="f_key" type="file">
<label>2. 证书链文件 (certificate.p7b)</label><input id="f_cert" type="file">
<button id="btn" onclick="go()">上传并验签导入车机</button><div id="msg"></div></div>
<script>
function toB64(f){{return new Promise((res,rej)=>{{const r=new FileReader();r.onload=()=>{{const a=new Uint8Array(r.result);let s='';for(let i=0;i<a.length;i++)s+=String.fromCharCode(a[i]);res(btoa(s));}};r.onerror=rej;r.readAsArrayBuffer(f);}});}}
async function go(){{
  const fk=document.getElementById('f_key').files[0], fc=document.getElementById('f_cert').files[0], msg=document.getElementById('msg');
  if(!fk||!fc){{msg.textContent='请同时选择 identity.pk8 与 certificate.p7b';return;}}
  msg.textContent='正在上传并验签...';
  try{{
    const r=await fetch('/upload',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{token:'{tok}',identity_b64:await toB64(fk),certificate_b64:await toB64(fc)}})}});
    const j=await r.json();
    msg.textContent=j.ok?('✅ 导入成功！类型: '+j.mfi.key_type+'，指纹: '+j.mfi.cert_sha256+'，车机已自动热加载。'):('❌ 失败: '+(j.error||'未知错误'));
  }}catch(e){{msg.textContent='❌ 网络错误: '+e;}}
}}
</script></body></html>"#
    );
    (StatusCode::OK, Html(html))
}

async fn qr_upload_handler(State(st): State<QrAppState>, Json(p): Json<UploadMfiPayload>) -> impl IntoResponse {
    if p.token.as_deref() != Some(st.token.as_str()) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "令牌无效或已过期"})));
    }
    let kb = match base64::engine::general_purpose::STANDARD.decode(p.identity_b64.trim()) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": format!("key base64 解码失败: {e}")}))),
    };
    let cb = match base64::engine::general_purpose::STANDARD.decode(p.certificate_b64.trim()) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": format!("cert base64 解码失败: {e}")}))),
    };
    let store = st.store.clone();
    match tokio::task::spawn_blocking(move || store.import_bytes(&kb, &cb)).await {
        Ok(Ok(mfi)) => (StatusCode::OK, Json(serde_json::json!({"ok": true, "mfi": mfi}))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e.to_string()}))),
    }
}
