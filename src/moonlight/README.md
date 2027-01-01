# Moonlight 2.5.2

Moonlight 让驻车用户从 QtCar 连接自己的 Sunshine 电脑。车机界面使用 Chromium，配对和串流由本地伴生服务处理。应用只在前台工作，沿用 PlaidBox 的驻车与视频限制。

- **适用范围**　[应用清单](../../apps/moonlight.stream/tpkg.json) 的安装筛选条件是 INFOZ、Model 3 和 Model Y 横屏、固件 2026.26 起和 Chromium 115 起。仅提供 Dock 入口，权限等级为 L4。
- **使用**　添加 Sunshine 主机地址，核对名称后配对，点应用封面启动。支持可达的 LAN 主机或已有的 Tailscale 路由。应用不配置 VPN，不更改系统路由。
- **窗口**　左上角按钮在原有顶栏内，播放过程中覆盖在画面左上角。若 QtCar 已完成同一次触摸触发的大小切换，应用直接确认目标状态。没有额外的顶栏高度。
- **媒体**　视频支持 VA-API、FFmpeg 和浏览器 WebCodecs。原生 EGL 路径按需更新半透明工具栏和触屏按键，顶部按钮闲置后收起。保留原生 Opus 解码，统一经 Web Audio 播放，低延迟模式下 AudioWorklet 动态调节缓冲。旧版原生音频选项不再生效。
- **手柄**　支持浏览器手柄。可选原生输入只读取可访问的游戏手柄设备。

## 原车 4G 串流建议

根据 **2.5.1** 的驻车实测反馈，车机使用原厂 4G 网络，且通过 Tailscale 与 Sunshine 主机建立 **UDP 点对点直连（direct）** 时，**1920 × 1080、30 FPS、视频目标码率约 10 Mbps** 在画面细节、帧率稳定性和操作响应之间取得了较好的平衡。使用 2.5.2 时，建议先以这组参数试串流，再根据实际链路质量调整。

在 **设置 → 视频** 中分别选择 1080p、30 FPS，将视频码率调至 10 Mbps 并保存。这个组合需要手动设置，「高清」预设为 60 FPS。升级会保留已有的画质设置。

- 10 Mbps 仅指视频目标码率，链路还要为音频、纠错和隧道封装预留带宽。信号质量、基站负载和主机上行均会影响体验。
- 若出现持续缺帧或断音，先把码率逐步降到 8 或 6 Mbps，必要时改用 720p、30 FPS。
- 如果 Tailscale 显示 `relay`（DERP 中继）且往返延迟偏高，优先检查能否恢复直连。降低码率能减轻拥塞，无法消除中继绕行带来的延迟。

## 源码布局

| 路径 | 用途 |
| --- | --- |
| [apps/moonlight.stream](../../apps/moonlight.stream/) | 元数据、Chromium 页面和启动脚本 |
| [src/companion](src/companion/) | Go 配对、本机 WebSocket、应用库和前台状态 |
| [src/worker.c](src/worker.c) 与 [原生显示](src/native_surface.c) | Moonlight 协议、视频、音频与手柄 |
| [scripts](scripts/) 与 [tests](tests/) | 可复现构建、ABI 审计、单元测试 |

启动脚本将运行文件部署到 `/run/appstore/services/moonlight.stream`，在 `tesla` 身份下运行 UI 服务与串流引擎。配对身份存放在 `/opt/games/var/Plugin.moonlight.stream`。界面只和本机私有端口通信。窗口请求固定作用于 Moonlight，拒绝从网页传入其他窗口名或任意系统调用。

## 构建和验证

在仓库根目录执行。已验证 Python 3.12、Go 1.26.12、Node.js 24 和 Zig 0.14.1。请将这些工具和 OpenSSL 加入 PATH。Windows 可使用 Git Bash 并将 `PYTHON` 设为 Python 可执行文件路径。

```bash
python3 -m venv src/moonlight/.venv
. src/moonlight/.venv/bin/activate
python3 -m pip install -r src/moonlight/scripts/requirements-build.txt
export ZIG=zig
bash scripts/build_moonlight_bin.sh --fetch --test
python3 src/moonlight/scripts/check_native.py
```

首次 `--fetch` 根据 [C 依赖清单](scripts/core-sources.json) 和 [开发包清单](scripts/build-packages.json) 校验 SHA-256，仅提取所需文件。Go 依赖固定在 [go.sum](src/companion/go.sum)，验证后生成本地 vendor。之后省略 `--fetch` 即可离线重复构建。依赖更新后请在干净工作区重新构建。

Go 服务使用 `CGO_ENABLED=0 GOAMD64=v1`，C 核心以 x86-64 基线编译。构建脚本自动检查动态库、GLIBC 符号上限及向量指令。Linux x86-64 可另用 `python3 src/moonlight/scripts/check_native.py --run` 运行三组不访问真实外设的测试。

## 签名打包

使用仓库自带的 SDK，并通过 `SIGN_KEY` 指定仓库外的开发签名密钥。请勿提交私钥、配对记录或本地配置。请为可选打包使用独立的空输出目录。

```bash
python3 sdk/tesla_app_sdk.py pack apps/moonlight.stream -o dist/moonlight --sign-key "${SIGN_KEY:?}"
```

仅需 Moonlight 时执行上面的单应用命令。在其他应用也已构建的环境里，可设置 `INCLUDE_MOONLIGHT=1` 运行 `scripts/pack_all.sh` 加入套件。默认六款应用的打包流程不要求安装 Moonlight 工具链。

## 测试边界

2.5.2 在独立仓库和社区目录分别完成构建、前端测试、Go 测试与 ABI 检查。测试者已确认完成 2.5.2 实车复测，详见 [PR #19](https://github.com/jiahao2333/PlaidBox-Apps/pull/19)。

**2.5.1 历史记录**　测试者在 2023 款 Model Y（AMD INFOZ，固件 2026.26.200.11）上反馈视频、音频和手柄识别正常，并确认已验证 P/D 挡切换、休眠唤醒、重启和卸载。实车 PlaidBox 为测试时的最新版，未单独记录精确版本号。实车 GPU 解码路径和端到端延迟没有单独测量。

2.5.1 模拟器另行覆盖了从 2.5.0 升级、Sunshine 配对、原生 X11 与 WebCodecs 两种路径各 16 次窗口切换。请按[贡献指南](../../CONTRIBUTING.md)在相应硬件上复测。

项目代码使用 AGPL-3.0。Moonlight Common C、ENet、nanors 及 Go 依赖按各自许可使用，见[第三方声明](../../apps/moonlight.stream/licenses/NOTICE.txt)。分发二进制时请同时提供对应源码、构建脚本和许可文本。
