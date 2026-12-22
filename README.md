# BgPicker

适用于 **niri**（Wayland）的纯 Rust 壁纸引擎与选图面板：支持静态图、动态视频、多层景深视差、概览实时 GPU 模糊、开机极速垫图，以及按需拉起、关闭即释放（**0 MiB** 常驻）的三页倾斜卡片选择器。

| 引擎 / 模式 | 桌面前景（`bgpicker:wallpaper`） | 概览模糊后景（`bgpicker:backdrop`） | 后端 |
| --- | --- | --- | --- |
| `full` / `normal`（默认） | 原图居中铺满 | 3-pass Dual-Kawase 图像空间缓存模糊 | `bgpicker-daemon` (EGL/GLES) |
| `full` / `parallax` | 跟随 niri 焦点窗口列水平视差 | 同源硬件渲染，默认同步视差（可独立开关） | `bgpicker-daemon` (EGL/GLES) |
| `video` / `normal` · `parallax` | 硬件优先异步单路解码（支持视差） | 单流共享，仅在概览打开与预热帧实时模糊 | `bgpicker-daemon` + `bgpicker-video` |
| `layered` | 2–8 层透明 PNG 分层深度视差 | 场景封面实时模糊（支持独立后景视差） | `bgpicker-daemon` (EGL/GLES) |
| `simple` | 本地 namespace 副本 `swaybg`（`bgpick-fg`） | `swaybg`（`^wallpaper$`）加载离线模糊图 | 双 `swaybg`（退出守护进程） |

## 安装与部署

### 系统依赖

```bash
# Arch Linux
sudo pacman -S --needed git rust pkgconf gcc ffmpeg libdrm wayland libxkbcommon imagemagick swaybg python util-linux

# Debian / Ubuntu
sudo apt update && sudo apt install -y git cargo rustc pkg-config gcc \
  libavformat-dev libavcodec-dev libswscale-dev libavutil-dev \
  libdrm-dev libwayland-dev libxkbcommon-dev libegl-dev \
  imagemagick ffmpeg swaybg python3 util-linux

# Fedora
sudo dnf install -y git cargo rust pkgconf-pkg-config gcc \
  ffmpeg-free-devel libdrm-devel wayland-devel libxkbcommon-devel mesa-libEGL-devel \
  ImageMagick ffmpeg swaybg python3 util-linux
```

### 一键部署与卸载

```bash
git clone -b rust https://github.com/lightwall35/bgpicker.git ~/playground/bgpicker
cd ~/playground/bgpicker
./deploy.sh                  # 检查依赖、release 编译、软链 ~/.local/bin、配置 niri 并启动
./deploy.sh --check-only     # 仅检查依赖；另有 --dry-run / --skip-niri-config / --no-binds
./uninstall.sh               # 彻底停止进程并清理配置/缓存/niri 条目（默认保留个人媒体）
```

> 若手动配置 `~/.config/niri/config.kdl`，只需添加自启动与概览背景规则（**不要**将 `^bgpicker:wallpaper$` 放入 backdrop）：
>
> ```kdl
> spawn-at-startup "/你的路径/bgpicker/target/release/bgpickerctl" "startup"
>
> layer-rule {
>     match namespace="^bgpicker:backdrop$"
>     match namespace="^wallpaper$"
>     place-within-backdrop true
> }
> ```

## 日常使用

### 媒体目录

默认扫描仓库内的三个目录（均被 Git 忽略，也可在 `config.toml` 的 `[paths]` 中自定义）：

- `wallpapers/`：静态图片（JPG / PNG / WEBP / GIF / BMP / JXL / AVIF / HEIF / EXR）
- `dynamic/`：动态视频（MP4 / MKV / WebM / MOV）
- `layered/<场景名>/`：分层视差场景，内含 2–8 张同尺寸编号图层（`01-背景.png`、`02-人物.png`…，底层不透明），可选 `preview-composite.jpg` 与 `scene.json`（如 `{"fit":"extend","travel":[0,0.00625,0.0132]}`）

### 选择器面板

按 `Mod+N` 或执行 `bgpickerctl picker toggle` 按需打开（有内容的目录自动参与切页，空目录自动跳过）：

| 操作 | 入口 |
| --- | --- |
| 切换静态 / 动态 / 分层页 | 鼠标滚轮上／下，或 `PageUp` / `PageDown` |
| 浏览与快速甩选 | `←` / `→`、`H` / `L`，或左键拖动 / 惯性轻甩（支持屏幕边缘鼠标回环） |
| 确认应用 / 关闭面板 | `Enter` 或单击卡片；`Escape` 或点击空白遮罩 |
| 文件名搜索 / 首末跳转 | `Ctrl+F`；`Home` / `End` |
| 原图放大预览 | 悬停停留 1.5 秒自动展开高分辨率预览 |
| 模式与转场切换 | 底部左侧切换「普通 / 视差」，右侧切换转场效果 |

### 常用命令

`deploy.sh` 会将 `bgpickerctl` 软链到 `~/.local/bin`（也可用仓库内 `./bgpicker.sh` 包装脚本；完整用法见 `bgpickerctl --help`）：

```bash
bgpickerctl status [--json]
bgpickerctl picker [toggle|open|close|next|prev]
bgpickerctl apply-static <图片> [--mode normal|parallax] [--keep-backdrop | --backdrop on|off|keep]
bgpickerctl apply-video [normal|parallax|toggle] [视频] [--keep-backdrop | --backdrop on|off|keep]
bgpickerctl mode [normal|parallax|toggle] [--keep-backdrop | --backdrop on|off|keep]
bgpickerctl backdrop-parallax [on|off|toggle]
bgpickerctl transition <名称>
bgpickerctl engine [status|full|simple|video|layered|toggle]
bgpickerctl config {path|init [--force]|check|dump [--json]}
bgpickerctl clear-cache [--deep] [--picker] [--disk] [--all]
./bgpicker_stats.sh [-w [秒数]]   # 查看守护进程与面板 CPU / PSS / VRAM 占用
```

## 转场效果与配置

面板底部提供 14 个切换按钮（全模式共用；切换到当前正在显示的同一张静态图/视频/分层时自动跳过动画）：

| 名称 | 配置值 | 效果简述 | 名称 | 配置值 | 效果简述 |
| --- | --- | --- | --- | --- | --- |
| 轻褪 | `fade` | 柔和淡入淡出 | 浮泡 | `bubble` | 磨砂圆泡绽放与飘起破灭气泡 |
| 斜拭 | `wipe` | 按设定角度斜向扫过 | 翻转 | `flip` | 9 行方格对角波浪 3D 翻牌 |
| 涟漪 | `wave` | 波浪边缘扫过画面 | 旋格 | `tiles` | 圆角方块双图接力旋转缩放 |
| 绽放 | `grow` | 从焦点向外圆形展开 | 裁切 | `slice` | 17° 白色斜切刀光劈开飞散 |
| 聚拢 | `outer` | 从四周向焦点收拢 | 飞笺 | `card` | 旧图圆角浮起轻蓄力倾斜飞出 |
| 织幕 | `strips` | 7 条 14° 磨砂水平带交错扫入 | 镜瞳 | `iris` | 相机七叶光圈旋转展开 |
| 百叶 | `curtain` | 9 条 14° 磨砂竖条交错拉开 | 随机 | `random` | 在 13 种效果中随机（可配 `random_pool`） |

> 如需关闭过渡动画，可在 `config.toml` 设置 `type = "none"` 或运行 `bgpickerctl transition none`。

主配置文件位于 `~/.config/bgpicker/config.toml`，守护进程通过 `inotify` 自动热重载且**绝不回写**用户配置；运行期状态与缓存分别存放在 `~/.local/state/bgpicker/` 与 `~/.cache/bgpicker/`。运行 `bgpickerctl config init` 即可生成带注释的默认配置，支持 `[paths]`、`[parallax]`、`[blur]`、`[transition]`、`[picker]`、`[video]`、`[startup]`、`[hooks]`（完整选项见 [`config.example.toml`](config.example.toml)）。

## 工作区结构与开发

- `crates/bgpicker-core`：XDG 路径、TOML/JSON 配置解析、视差几何数学、niri IPC、协议与缩略图/垫图缓存
- `crates/bgpicker-gfx`：Wayland EGL/GLES 双层渲染器、pre-EGL `wl_shm` 启动垫图、13 种 GPU 转场与 Dual-Kawase 模糊
- `crates/bgpicker-video`：FFmpeg C FFI 异步单路硬件优先解码与三缓冲帧池
- `crates/bgpicker-splash`：独立轻量 `wl_shm` 开机垫图 CLI
- `crates/bgpicker-daemon`：单线程 Actor 状态机、`bgpicker-daemon` 与 `bgpickerctl`
- `crates/bgpicker-picker`：纯 Rust Wayland 倾斜卡片选择器（旧版 QML/Qt6/Python 前端已归档至 `legacy/`，设置 `BGPICKER_USE_QS=1` 可临时回退）

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 -m unittest discover -s tests -v
```

版本演进记录见 [`UPDATES.md`](UPDATES.md)。

## 来源

轮播灵感基于 [motor-dev/wallpaperCarousel](https://github.com/motor-dev/wallpaperCarousel)，视差交互参考 [StatIndet/quickshell](https://github.com/StatIndet/quickshell)，原生渲染基于 [niri IPC](https://niri-wm.github.io/niri/IPC.html)、`smithay-client-toolkit` 与 `zwlr-layer-shell-v1`。
