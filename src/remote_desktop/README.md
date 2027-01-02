# 特斯拉远程桌面 (`remote.desktop` v1.4.1)

本应用由社区开发者 [@Bruce-Ming](https://github.com/Bruce-Ming) 贡献，源自独立开源项目 **[Bruce-Ming/tesla-remote-desktop](https://github.com/Bruce-Ming/tesla-remote-desktop)**；本仓库维护其 PlaidBox 商店原生集成、静态编译与安全加固版本。

`remote.desktop` 为 Tesla 车机提供轻量级远程桌面能力：由静态 C11 伴生守护进程 `remotedesk-d` 驱动，同时支持**浏览器扫码远控（HTML5 WebSocket，默认 `:6080`）**与**原生 VNC 代理（强制 VNC Auth DES，默认 `:5900`）**，可直接经由 Wi-Fi、Tailscale 或 ZeroTier 访问，不修改系统只读根分区。

![远端浏览器 PIN 登录界面](../../docs/images/remote-desktop-overview.png)

![车机端控制面板与远端实时远控画面](../../docs/images/remote-desktop-control.png)

---

## 适用范围与使用方式

- **适用平台**：详见 [应用清单](../../apps/remote.desktop/tpkg.json)，支持 AMD Ryzen (`infoz`) 与 Intel Atom (`ice`) 横屏车机，固件 `>= 2024.14`、Chromium `>= 115`，权限等级 `L4`，提供 Dock + 顶栏胶囊 + 开关中心三形态。
- **默认关闭**：安装后服务默认处于停止态（`default_enabled: false`，0 进程占用、0 防火墙放行端口）。
- **按需启用**：
  1. 在 PlaidBox 应用商店安装「特斯拉远程桌面」并刷新车机 UI。
  2. 在车机顶栏「开关」中心开启「特斯拉远程桌面」，守护进程启动并仅在 `lo`、`wlan+`、`tailscale+`、`zt+` 接口动态放行端口。
  3. 从启动器打开 **Tesla Remote Desk**，用手机或电脑扫描车机二维码（使用 `#pin=` 片段避免历史/代理泄漏访问码），或在原生 VNC 客户端（如 macOS 屏幕共享 / TigerVNC）输入车机 IP 与 6 位 PIN 连接。
  4. 使用完毕后关闭顶栏开关，守护进程、按需 `x11vnc`、亮屏保活及 `iptables` 规则将自动清理。

---

## 核心特性与安全设计

- **双协议入口**：
  - 浏览器 HTML5 WebSocket（`:6080`）：支持 5 档自适应画质（`ultrafast` 0.33x / `fast` 0.5x / `balanced` 0.75x / `hd` 1.0x / `lossless`）、脏区增量刷新与自适应码流。
  - 原生 VNC 代理（`:5900`）：支持在车机面板随时开关并联动动态解绑监听端口与回收 `:5900` 防火墙规则；强制 RFB `003.008` VNC Auth DES 校验。
- **原生触控注入**：直写车机 `/dev/input/touch` 多点触控设备，支持点按、拖拽与滚轮手势，键盘输入经本地 RFB 通道转发。
- **低功耗与休眠友好**：
  - `x11vnc` 仅在有远端客户端接入时按需拉起，全部断开空闲超过 60 秒后自动回收。
  - 息屏 / `loadshed` / `lowpower` / `sentry` 静默模式下暂停轮询与周期性写入，不阻断车辆正常休眠；连接期间可按需续租防休眠并在断开或停止服务时主动释放。
- **行车与访问安全护栏**：
  - **P 档安全联锁**：零 fork 读取 `/run/appstore/gear.cache`，非 P 档自动强制锁定只读并拦截触控与唤醒指令，挂回 P 档恢复。
  - **全局只读锁**：车主在车机端开启「全局只读模式」后，远端客户端无法通过协议自行解除只读或执行屏幕控制。
  - **防跨站与防爆破**：校验 `X-Requested-With` 与 WebSocket `Origin == Host`（拦截 CSWSH）；HTTP 与 VNC 共享 5 次错误 PIN 30 秒锁定计数；换码（`换一个 PIN`）立即踢出旧会话并重置计数；配置文件 `config.json` 原子写入 `0600` 权限，运行日志全程脱敏（`pin=******`）。

---

## 源码布局

| 路径 | 用途 |
| --- | --- |
| [apps/remote.desktop](../../apps/remote.desktop/) | 应用清单、车机管理页 (`index.html`)、远控前端 (`remote.html`)、`helper.sh` 与 `service/run` |
| [src/remote_desktop](.) | 纯 C11 静态守护进程 `remotedesk-d` 源码（HTTP/WS、VNC DES 代理、RFB/JPEG 编码、evdev 触控、x11vnc 管理） |
| [Dockerfile.remotedesk](../../Dockerfile.remotedesk) 与 [build_remotedesk_bin.sh](../../scripts/build_remotedesk_bin.sh) | 基于 Alpine musl 的可复现静态构建与 7 目标文件零 AVX/AVX2/BMI 审计 |

---

## 构建与打包

在仓库根目录执行（需要 Docker）：

```bash
# 1. 构建静态 C11 remotedesk-d 并执行零 AVX/AVX2/BMI 指令审计
bash scripts/build_remotedesk_bin.sh

# 2. 使用仓库 SDK 离线签名打包单个应用（勿将 .key 私钥提交至仓库）
python3 sdk/tesla_app_sdk.py pack apps/remote.desktop -o dist/pkgs --sign-key "${SIGN_KEY:?}"
```

`remote.desktop` 已纳入默认 7 款应用套件，构建完伴生二进制后也可直接通过 `bash scripts/pack_all.sh dist` 一并打包与建源。

---

## 开源协议

本仓库中的集成与修改代码遵循根目录的 **[GNU AGPL-3.0](../../LICENSE)** 协议；上游独立项目 [Bruce-Ming/tesla-remote-desktop](https://github.com/Bruce-Ming/tesla-remote-desktop) 的原始 MIT 许可文本保留于 [MIT-remote-desktop.txt](../../apps/remote.desktop/licenses/MIT-remote-desktop.txt)。
