# BgPicker：壁纸选择、实时 GPU 模糊背景与视差引擎

适用于 **niri**（Wayland）的壁纸工具。`rust` 分支将静态壁纸、动态视频壁纸、视差排版、换图过渡着色器、概览实时模糊、极速开机垫图独立守护进程（`bgpicker-splash`），以及按需拉起的纯 Rust 三页倾斜卡片选择器（`bgpicker-picker`）全面整合进同一套 Rust 工作区，面板关闭即退出释放（**0 MiB** 常驻内存/显存）；同时仍保留 `Quickshell` 旧版前端作为可选回退（`BGPICKER_USE_QS=1`），简洁模式则使用两个受管理的 `swaybg` 实例极简运行。

| 引擎 / 模式 | 清晰前景（`bgpicker:wallpaper`） | 概览模糊后景（`bgpicker:backdrop`） | 渲染后端 |
| --- | --- | --- | --- |
| `full` / `normal`（默认） | 原图居中铺满 | 原图 3-pass Dual-Kawase 实时／图像空间缓存模糊 | `bgpicker-daemon` (EGL + GLES) |
| `full` / `parallax` | 跟随 niri 焦点窗口列水平视差平移 | 同一套硬件渲染，默认随前景同步视差（支持 `--keep-backdrop`／独立开关） | `bgpicker-daemon` (EGL + GLES) |
| `video` / `normal` | 硬件优先异步单解码器播放 | 单流共享，仅在概览打开与切入预热期实时 Dual-Kawase 模糊 | `bgpicker-daemon` + `bgpicker-video` |
| `video` / `parallax` | 视频跟随 niri 焦点列水平视差平移 | 单流共享，默认同步视差或独立控制 | `bgpicker-daemon` + `bgpicker-video` |
| `simple` | 仅更改 namespace 的本地 `swaybg` 副本（`bgpick-fg`） | `swaybg`（`^wallpaper$`）加载预生成静态模糊图 | 双 `swaybg`（退出守护进程与选择器） |

> 注：所有绘制与过渡特效均由 `bgpicker-daemon` 内部 OpenGL ES 管线完成，不再依赖外部 `awww-daemon` 进程；命令行与持久化状态已统一为主名称 `normal`（并静默兼容旧版 `awww` 别名）。

## 视频壁纸与选择器

将 MP4、MKV、WebM 或 MOV 视频放在 `dynamic/`；将 JPG、JPEG、PNG、WEBP、GIF、BMP、JXL、AVIF、HEIF 或 EXR 图片放在 `wallpapers/`（个人媒体文件默认被 Git 忽略）。

```bash
./bgpicker.sh video normal             # 普通视频：清晰前景与概览模糊后景
./bgpicker.sh video parallax           # 视频视差（默认同步开启模糊后景视差）
./bgpicker.sh video parallax "/绝对路径/视频.mp4"
./bgpicker.sh video next               # 按文件名顺序切换 dynamic/ 中的视频
./bgpicker.sh video                    # 查看当前引擎、视频模式与文件
./bgpicker.sh engine full              # 恢复完整静态壁纸模式
./bgpicker.sh engine simple            # 切换到双 swaybg 简洁模式
./bgpicker.sh status                   # 查看守护进程与输出状态
./bgpicker.sh startup-placeholder [on|off|toggle]  # 开机垫图开关（默认 on）
./bgpicker.sh placeholder-cache [on|off|toggle]    # 高清垫图与 BGPX 位图缓存开关（默认 on）
./bgpicker.sh clear-cache [--deep] [--picker] [--disk] [--all]  # 手动清理空闲缓存与内存
./bgpicker_stats.sh [-w [秒数]]        # 一键抓取 bgpicker-daemon 与按需面板的 CPU/PSS/VRAM 占用
```

也可以直接使用编译好的 `bgpickerctl` 客户端（位于 `target/release/bgpickerctl` 或环境变量 `BGPICKERCTL` 指定路径）：

```bash
bgpickerctl status [--json] [--no-start]
bgpickerctl picker [toggle|open|close|next|prev]
bgpickerctl apply-static <图片路径> [--mode normal|parallax] [--keep-backdrop | --backdrop <on|off|keep>]
bgpickerctl apply-video [normal|parallax|toggle] [视频路径] [--keep-backdrop | --backdrop <on|off|keep>]
bgpickerctl mode [normal|parallax|toggle] [--keep-backdrop | --backdrop <on|off|keep>]
bgpickerctl backdrop-parallax [on|off|toggle]
bgpickerctl startup-placeholder [on|off|toggle]
bgpickerctl placeholder-cache [on|off|toggle]
bgpickerctl transition [fade|wipe|wave|grow|outer|strips|curtain|bubble|flip|tiles|slice|card|iris|random|none]
bgpickerctl engine [status|full|simple|video|toggle]
bgpickerctl config {path|init [--force]|check|dump [--json]}
bgpickerctl reload-settings
bgpickerctl clear-cache [--deep] [--picker] [--disk] [--all]
```

按 `Mod+N`（或 `./bgpicker.sh toggle`）按需拉起原生纯 Rust 选择器面板 `bgpicker-picker`：
- **按需零常驻与自动对齐页面**：关闭或确认换图后进程自动退出，空闲占用 **0 MiB**；打开时定位到当前壁纸类型对应的静态、动态或分层页。
- **丝滑交互与动画**：支持键盘、鼠标滚轮上下切页、鼠标左键左右拖动与惯性轻甩选图、悬停无跳变连续弹簧缩放、长按 1.5 秒高分辨率原图放大预览，以及面板与顶部 `Ctrl+F` 搜索框的可中断平滑打开/关闭过渡动画。
- **缩略图与模式控制**：静态与动态页目录通过 `bgpickerctl catalog` 扫描生成，统一以 `1280×672` JPG 缩略图缓存至 `~/.cache/bgpicker/{image,video}-thumbnails/`；面板底部提供“普通／视差”倾斜开关与 9 种切换效果按钮，切换效果全局共用，普通／视差在静态与动态页各自独立保存。

### 视频解码与实时模糊机制

- **单路解码共享前后景**：`bgpicker-video` 守护线程通过 FFmpeg C FFI（优先自动探测硬件加速与零拷贝，不可用时回退软件解码）解码单路视频并写入三缓冲队列，同时供前景和概览后景使用，不再需要双播放器或 `ffmpeg` 预先转码整段 1080p 模糊视频缓存。
- **GPU Dual-Kawase 模糊与防闪烁缓存**：后景窗口 `bgpicker:backdrop` 通过 3-pass `DualKawaseBlur` 降采样／升采样着色器直接生成模糊图。静态图启用图像空间缓存（按源图计算，最大 1920×1080 约束下的 FBO 链，仅在换图或首帧计算一次），视差平移期间直接裁剪采样，消除移动时的采样闪烁；视频则仅在 `niri` 概览打开期间（以及刚切换视频的前 4 帧预热期）更新模糊金字塔，概览关闭时跳过模糊计算以节省 GPU 资源。
- **切换体验**：切换视频、视频与静态互切，都在同一组 EGL 表面内直接播放 9 种着色器换图动画，并在过渡期间各自冻结旧画面的 `old_mode_blend`、原子提交目标模式，避免静态与视频跨普通/视差互切时旧画面提前硬平移跳变。切换视频时在后台等待新视频首帧就绪（`min_ready_frames: 2`）再开启过渡，过渡完成后释放旧解码流；静态壁纸按原图首帧纹理加载；`scene.pkg` 与网页壁纸不能直接播放。

## 简洁模式

除完整与视频模式外，可将引擎切换为极简的双 `swaybg` 模式：

```bash
./bgpicker.sh engine simple  # 切换到简洁模式
./bgpicker.sh engine full    # 恢复完整模式（先提交第一帧后再退出 swaybg）
./bgpicker.sh engine toggle  # 在 full 与 simple 之间切换
./bgpicker.sh engine         # 查看当前模式
```

简洁模式通过 `simple_wallpaper.sh` 启动两个 `swaybg`：一个使用系统 `swaybg`（默认 namespace `wallpaper`）绘制概览模糊图，另一个生成仅修改了 Wayland layer namespace（`bgpick-fg`）的本地副本 `~/.cache/bgpicker/swaybg-front` 绘制桌面清晰前景，同时停止 Quickshell 选择器与 `bgpicker-daemon` 守护进程。切换回 `full` 或 `video` 时会先等待 `bgpicker-daemon` 完成首帧提交再安全清理 `swaybg`。

此外，`bgpicker-daemon` 在应用静态壁纸时也会在后台异步更新兼容模糊图（`~/.cache/bgpicker/blur/` 及 `~/.cache/current_swaybg_img`），以便 `simple` 模式切换或锁屏程序（如 `swaylock`）直接复用。

## 从零部署指南（新机器完整安装与彻底清除）

### 1. 系统依赖清单

- **构建 `bgpicker-daemon` / `bgpickerctl` / `bgpicker-picker` / `bgpicker-splash`**：Rust 工具链（`cargo`、`rustc`）、`pkg-config`、C 编译器（`cc`/`gcc`）、FFmpeg 与 DRM/Wayland 开发库（`libavformat`、`libavcodec`、`libswscale`、`libavutil`、`libdrm`、`wayland-client`、`wayland-egl`、`libxkbcommon`）。
- **完整／视频运行期**：Wayland 合成器（`niri` 会话提供 `NIRI_SOCKET`）、EGL / OpenGL ES 运行时、`ImageMagick`（`magick`，静态缩略图与兼容模糊图）、`ffmpeg` CLI（视频缩略图与开机视频封面提取）、`Bash`、`Python 3`；原生面板不再依赖常驻 `Quickshell`（如需回退旧版 QML 面板，可设置 `BGPICKER_USE_QS=1` 并安装 `Quickshell`）。
- **简洁模式补充依赖**：`swaybg`、`util-linux`（`flock`）。

各发行版可直接按需安装依赖：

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

### 2. 一键从零部署（推荐）

在新机器上拉取代码、放入媒体文件后直接执行 `./deploy.sh` 即可完成全流程：

```bash
git clone -b rust https://github.com/lightwall35/bgpicker.git ~/playground/bgpicker
cd ~/playground/bgpicker

# 可选：提前检查本机依赖是否齐全（不修改任何文件）
./deploy.sh --check-only

# 将个人壁纸图片放入 wallpapers/，动态视频放入 dynamic/，然后一键编译并部署：
./deploy.sh
```

`deploy.sh` 会依次完成以下工作（全部操作幂等，可随时重复运行）：
1. 检查编译与运行期依赖，缺少构建库时输出当前发行版对应的安装命令。
2. 创建 `wallpapers/`、`dynamic/`、`layered/` 及 `${XDG_CONFIG_HOME:-~/.config}/bgpicker/`，并在不存在 `config.toml` / `settings.json` 时从 `config.example.toml` 复制默认配置。
3. 执行 `cargo build --release`，编译 `bgpicker-daemon`、`bgpickerctl`、`bgpicker-picker` 与 `bgpicker-splash`。
4. 将上述 4 个可执行文件软链接到 `~/.local/bin`（可用 `--no-bin-link` 或 `--bin-dir` 自定义）。
5. 自动备份 `~/.config/niri/config.kdl` 后写入受管理的开机自启动、`layer-rule` 概览模糊规则与默认快捷键（若无冲突），并自动调用 `niri validate` 校验语法（校验失败自动回滚）。
6. 若当前处于活跃 Wayland 会话，自动开启 `startup-placeholder` 与 `placeholder-cache` 并拉起 `bgpicker-daemon`。

常用参数：

```bash
./deploy.sh --dry-run             # 仅预览将要执行的步骤，不改写任何文件
./deploy.sh --skip-build          # 跳过 cargo build --release
./deploy.sh --skip-niri-config    # 仅编译与软链，不改动 niri 配置
./deploy.sh --no-binds            # 不自动添加 Mod+N 等默认快捷键
./deploy.sh --no-start            # 部署后不立即拉起守护进程
./deploy.sh --niri-config /path/to/config.kdl
```

### 3. 手动编译、niri 自启动与开机垫图说明

如希望手工部署，可先执行构建：

```bash
cargo build --release
```

编译产物位于 `target/release/bgpicker-daemon`、`target/release/bgpickerctl`、`target/release/bgpicker-picker` 与 `target/release/bgpicker-splash`。通过 `./bgpicker.sh` 等包装脚本调用时，若未找到预编译二进制也会自动触发一次 release 构建；运行 `./bgpicker.sh start` 会仅拉起守护进程（选择器面板保持按需启动）。

在 `~/.config/niri/config.kdl` 顶部加入守护进程自启动。`bgpicker-daemon` 先通过同一 Wayland 连接提交 `wl_shm` 垫图，收到 `wp_presentation` 呈现反馈后再初始化 EGL。呈现等待最多 250 ms，超时或协议不可用时继续启动。收到有效 EGL 壁纸帧的 `wl_surface.frame` 回调后撤掉垫图。

```kdl
spawn-at-startup "/你的路径/bgpicker/target/release/bgpickerctl" "startup"
```

`~/.cache/bgpicker/daemon.log` 中的 `bgpicker-startup` 记录可与 `journalctl -b -o short-monotonic` 对齐，分别查看垫图提交、实际呈现和 EGL 初始化的耗时。

添加如下 `layer-rule` 将模糊层放入 niri 概览背景（**不要**将 `^bgpicker:wallpaper$` 放入 backdrop）：

```kdl
layer-rule {
    match namespace="^bgpicker:backdrop$"
    match namespace="^wallpaper$" // 简洁模式的模糊 swaybg
    place-within-backdrop true
}
```

### 4. 部署后快速验证

```bash
bgpickerctl status       # 检查 niri_connected: true、outputs 与当前引擎状态
./bgpicker.sh toggle     # 呼出纯 Rust 选择器面板（或按 Mod+N）
```

### 5. 彻底清除与卸载（`./uninstall.sh`）

需要彻底移除本工具或其运行时数据时，直接运行：

```bash
./uninstall.sh           # 交互确认后彻底清理；加 --dry-run 可先预览清理清单
./uninstall.sh -y        # 无交互直接执行清理
```

`uninstall.sh` 默认会：
1. 优雅停止所有运行中的 `bgpicker-daemon`、`bgpicker-picker`、`bgpicker-splash`、相关 `swaybg` 与可选 `Quickshell` / `awww` 进程。
2. 自动备份 `~/.config/niri/config.kdl` 并清除其中所有 BgPicker 相关的 `spawn-at-startup`、`layer-rule` 与快捷键条目，然后执行 `niri validate` 校验（失败自动恢复）。
3. 删除 `~/.local/bin` 中指向本仓库的二进制软链接。
4. 彻底删除 `${XDG_CONFIG_HOME:-~/.config}/bgpicker/`、`${XDG_STATE_HOME:-~/.local/state}/bgpicker/`、`${XDG_CACHE_HOME:-~/.cache}/bgpicker/`（含缩略图、模糊缓存、`startup-placeholder/`、`startup-splash-fg.bin` 与日志）、遗留的 `~/.cache/current_swaybg_img` 及运行期 IPC 套接字，并清理 `target/`、`native/build/` 等编译产物（可用 `--keep-target` 保留 `target/`）。

为防误删个人壁纸，默认保留 `wallpapers/`、`dynamic/`、`layered/` 与仓库源码目录；若确定连同个人媒体或整个目录一并抹除，可显式追加：

```bash
./uninstall.sh -y --purge-media   # 同时清空 wallpapers/ 与 dynamic/ 中的个人媒体
./uninstall.sh -y --purge-repo    # 连同整个仓库目录一并删除（谨慎使用）
```

## 使用

### 分层视差

用原有快捷键或 `./bgpicker.sh toggle` 打开选择器，滚轮可在静态图片、动态视频和分层壁纸之间翻页，确认卡片即可应用对应类型。也可用命令行启用已有分层素材。

```bash
./bgpicker.sh engine layered ./layered/spring-collage
./bgpicker.sh engine layered     # 恢复上次选择，首次使用时选择第一个有效场景
./bgpicker.sh engine full        # 返回原本的普通壁纸
```

自动发现只扫描项目的 `layered/`。每套场景放在一个子目录，例如 `layered/spring-collage/`。打开选择器时会重新扫描，无需注册。有效场景包含 2–8 张尺寸一致的编号图层，按 `01-背景.png`、`02-人物.png`、`03-前景.png` 从后到前排列，最底层完全不透明。隐藏目录和未通过校验的场景不会显示。当前目录可用 `bgpickerctl layered-catalog` 查看。

每套场景可保留一张 `preview-composite.jpg`，供选择器封面和概览模糊使用。用可选的 `scene.json` 设置布局和移动幅度，例如 `{"fit":"extend","travel":[0,0.00625,0.0132]}`。选择器底部设置的换图动效适用于三类壁纸之间的切换。

启动时若上次处于分层模式，守护进程会恢复上次场景。若场景已移除，会尝试按目录名选择第一套通过校验的场景。没有可用场景时会尝试恢复上次的普通壁纸。旧的项目根目录 `layered-<场景名>` 保存路径可迁移到新的 `layered/<场景名>/`。

#### 独立预览进程

在 niri 终端中运行。进程在前台绘制壁纸，跟随每块屏幕的活动窗口列。按 `Ctrl+C` 退出，显示原先的桌面壁纸。该入口独立于选择器和守护进程，不写入壁纸设置。

```bash
./bgpicker.sh layered ./layered/marisa
./bgpicker.sh layered --fit extend --travel 0,0.00625,0.0132 ./layered/spring-collage
```

素材目录用 `01-背景.png`、`02-人物.png`、`03-前景.png` 等连续编号表示从后到前的顺序，也可以在命令行按顺序传入文件。支持 2 到 8 层，要求画布尺寸一致、最底层完全不透明。上层 PNG 的透明通道用于合成。

- `--travel` 为每层指定从画面居中到任一端点的最大偏移，占缩放后素材宽度的比例。正值随焦点向右移而向左滑动，负值反向。默认背景固定，最近层的幅度为 1.8%。
- `--fit cover` 默认铺满屏幕并预留横移空间。`--fit extend` 保留完整构图，由底图边缘像素填满空白，适合纸底拼贴。
- `--output NAME` 只在指定屏幕显示。`--columns` 和 `--duration` 分别调整列数跨度和平移时长。`--progress 0.5` 固定在中间，`0` 和 `1` 是两端。

也可以用同一个 GPU 渲染器输出静态 PNG 来检查构图，无需连接 Wayland。

```bash
./bgpicker.sh layered --fit extend --progress 1 --render /tmp/spring-preview.png --size 1920x1080 ./layered/spring-collage
```

此实验入口暂时没有独立的概览模糊层。完整参数见 `./bgpicker.sh layered --help`。

| 操作 | 入口 |
| --- | --- |
| 显示／关闭选择器 | `./bgpicker.sh toggle`（或 `bgpickerctl picker toggle`） |
| 静态／动态／分层页切换 | 鼠标滚轮上／下，或 `PageUp` / `PageDown` |
| 浏览 | `←` / `→`、`H` / `L`，或鼠标左键左右拖动 / 惯性轻甩 |
| 应用／关闭 | `Enter` / 点击卡片；`Escape` / 点击空白遮罩 |
| 搜索文件名 | `Ctrl+F`（支持平滑弹入与打断收起） |
| 首张／末张 | `Home` / `End` |
| 放大预览 | 停留在当前卡片 1.5 秒自动展开高分辨率原图预览 |
| 普通／视差模式切换 | 选择器底部中央的倾斜分段选项 |
| 选择换图效果 | 底部右侧的 9 种切换效果按钮，全模式共用；下次应用壁纸时生效 |

命令行操作示例：

```bash
./bgpicker.sh mode                 # 显示已保存的静态模式
./bgpicker.sh mode parallax        # 用当前壁纸启用视差（默认同步开启模糊背景视差）
./bgpicker.sh mode normal          # 恢复居中填充模式（默认同步关闭模糊背景视差，兼容 awww 别名）
./bgpicker.sh mode toggle
./bgpicker.sh transition wave      # 保存共用的换图效果
./bgpicker.sh transition           # 查看当前效果及参数
./bgpicker.sh backdrop-parallax on # 独立开启模糊背景视差
./bgpicker.sh backdrop-parallax off
bgpickerctl apply-static ./wallpapers/A.png
```

若希望切换前景视差时保留模糊背景当前的视差开关状态，或显式覆盖背景模式，可直接通过 `bgpickerctl` 传入参数：

```bash
bgpickerctl mode parallax --keep-backdrop
bgpickerctl apply-static ./wallpapers/A.png --mode parallax --backdrop off
bgpickerctl apply-video parallax ./dynamic/demo.mp4 --backdrop keep
```

单纯应用新图片而不显式指定 `--mode` 时（如 `bgpickerctl apply-static ./wallpapers/B.png` 或选择器确认换图），会继续保留用户自定义的“前景 + 后景视差”组合状态。

默认通过原生 `bgpickerctl picker` 控制面板；若设置 `BGPICKER_USE_QS=1` 回退旧版 Quickshell 面板，原有 `qs ipc` 入口仍保持兼容：

```bash
bgpickerctl picker toggle
bgpickerctl picker next
bgpickerctl picker prev
bgpickerctl picker close
```

## 换图效果、视差与配置

| 界面名称 | 配置值 | 效果 |
| --- | --- | --- |
| 轻褪 | `fade` | 新旧壁纸淡入淡出 |
| 斜拭 | `wipe` | 按角度扫过画面 |
| 涟漪 | `wave` | 波浪边缘扫过画面 |
| 绽放 | `grow` | 从指定中心向外展开 |
| 聚拢 | `outer` | 从外侧向中心收拢 |
| 织幕 | `strips` | 7 条水平带 14° 斜边左右交错扫入（带半透明磨砂拖尾） |
| 百叶 | `curtain` | 9 条 14° 倾斜竖条上下交错拉开（带半透明磨砂拖尾） |
| 浮泡 | `bubble` | 3 层交错磨砂圆泡从焦点绽放并伴随高光小气泡飘起化环破灭 |
| 翻转 | `flip` | 9 行方格按对角波浪做 3D 透视翻牌，旧图背面无缝翻出新图（缝隙透出半透明磨砂） |
| 旋格 | `tiles` | 9 行圆角方块按对角波浪双图接力旋转缩放，旧图旋退同时新图旋入展开 |
| 裁切 | `slice` | 17° 白色斜切刀光一刀劈开旧图，两半带半透明磨砂拖尾错位刚体飞散露出新图 |
| 飞笺 | `card` | 旧图柔和缩小圆角化并浮起带投影，轻蓄力后倾斜 9° 向左甩出露出下方新图 |
| 镜瞳 | `iris` | 相机七叶光圈从中心旋转 64° 展开，带 7 条叶片重叠投影、亮边与内阴影 |
| 随机 | `random` | 每次在前十三种效果中随机选一种（可在 `config.toml` 用 `random_pool` 自定义） |

> 如需关闭过渡动画，仍可在 `config.toml` 中设置 `type = "none"` 或通过 `bgpickerctl transition none` 切换。

- **同面平滑模式切换**：普通（居中填充）与视差模式切换时，在同一个 EGL 表面内插值更新采样矩形与平移权重（`modeTransitionMs`，默认 `500` ms），无多渲染器交接闪烁。
- **niri 事件驱动**：`bgpicker-daemon` 直接连接 `NIRI_SOCKET` 监听工作区与焦点窗口列变化，按每块输出独立计算视差进度并以 `OutCubic` 缓动推进动画；空闲时重置帧调度锚点并仅按需重绘，不会把闲置时长计入动画第 0 帧。
- **配置热重载与状态分离**：守护进程通过 `inotify` 监听 `${XDG_CONFIG_HOME:-~/.config}/bgpicker/` 下的 `config.toml`（主配置，支持 `#` 注释，也可回退兼容旧 `settings.json`），也可手动执行 `bgpickerctl reload-settings`。程序与 `bgpickerctl` **绝不回写**用户的 `config.toml`；面板内点击转场或执行 `bgpickerctl transition` 仅写入 `${XDG_STATE_HOME:-~/.local/state}/bgpicker/transition`。

首次使用可生成默认配置（若已有旧 `settings.json` 会自动迁移其中参数）：

```bash
bgpickerctl config init    # 生成 ~/.config/bgpicker/config.toml
bgpickerctl config check   # 校验 TOML 语法与键名
bgpickerctl config dump    # 查看当前生效的完整配置（支持 --json）
```

完整配置分组见 [`config.example.toml`](config.example.toml)（支持 `[paths]`、`[parallax]`、`[blur]`、`[transition]`、`[picker]`、`[video]`、`[startup]`、`[hooks]`；当 `config.toml` 不存在时仍兼容读取 `settings.json`）：

| 分组 | 常用键与默认值 | 说明 |
| --- | --- | --- |
| `[paths]` | `wallpapers_dir` / `videos_dir` / `layered_dir` | 自定义媒体目录（支持 `~` 与 `$HOME`，留空则使用仓库内目录） |
| `[parallax]` | `zoom = 1.12`, `column_span = 6`, `duration_ms = 350`, `mode_transition_ms = 500`, `max_texture_size = 8192` | 视差放大倍率、跨列进度、切换与平滑时长、最大解码尺寸 |
| `[blur]` | `passes = 3`, `offset = 1.25`, `saturation = 1.12`, `brightness = -0.04`, `compat_size = "1920x1080"`, `compat_sigma = 20.0` | 概览背景 Dual-Kawase 模糊参数与锁屏兼容静态模糊参数 |
| `[transition]` | `type`, `duration_ms = 800`, `fps = 60`, `angle = 45.0`, `position = [0.5, 0.5]`, `wave = [20.0, 20.0]`, `random_pool` | 转场效果、`random_pool` 随机池白名单及几何/波浪参数 |
| `[picker]` | `carousel_mode = "wrap"`, `overlay_opacity = 0.80`, `corner_radius = 12.0`, `item_width = 300.0`, `item_height = 420.0`, `skew_factor = -0.35`, ... | 选图面板外观、卡片尺寸、倾斜与长按/悬停缩放参数 |
| `[video]` | `hw_accel = "auto"`, `buffer_pool_size = 8`, `sw_threads = 0` | 视频硬解策略（`auto`/`cuda-first`/`cuda`/`vaapi`/`software`，`BGPICKER_VIDEO_HW` 可覆盖） |
| `[startup]` | `placeholder`, `placeholder_cache`, `backdrop_parallax` | 无对应 state 文件时的默认启动开关 |
| `[hooks]` | `on_apply` | 应用壁纸后异步执行的外部命令（提供 `BGPICKER_MEDIA_PATH`/`_MODE`/`_ENGINE`/`_KIND`） |

## 状态、缓存与环境变量

| 路径 | 内容 |
| --- | --- |
| `wallpapers/`、`dynamic/` | 本地静态图片与动态视频原文件 |
| `layered/<场景名>/` | 已处理的分层场景和封面 |
| `${XDG_STATE_HOME:-~/.local/state}/bgpicker/current_wallpaper` | 上次成功应用的静态原图路径 |
| `${XDG_STATE_HOME:-~/.local/state}/bgpicker/engine` | `full`／`simple`／`video`／`layered`（默认 `full`） |
| `${XDG_STATE_HOME:-~/.local/state}/bgpicker/layered-wallpaper` | 上次成功应用的分层场景目录 |
| `${XDG_STATE_HOME:-~/.local/state}/bgpicker/mode` | 完整模式静态偏好：`normal`／`parallax`（兼容旧 `awww`） |
| `${XDG_STATE_HOME:-~/.local/state}/bgpicker/backdrop_parallax` | 模糊背景视差开关：`on`／`off` |
| `${XDG_STATE_HOME:-~/.local/state}/bgpicker/video-wallpaper`、`video-mode` | 上次视频路径及 `normal`／`parallax` 模式 |
| `${XDG_STATE_HOME:-~/.local/state}/bgpicker/transition` | 当前选中的转场效果（与只读 `config.toml` 分离） |
| `${XDG_STATE_HOME:-~/.local/state}/bgpicker/startup_placeholder`、`placeholder_cache` | 开机垫图与高分辨率缓存开关（默认 `on`） |
| `${XDG_STATE_HOME:-~/.local/state}/bgpicker/startup-placeholder-{front,back}.pid`、`startup-placeholder.lock` | 独立开机垫图进程 PID 与防重排他锁 |
| `${XDG_STATE_HOME:-~/.local/state}/bgpicker/simple-{front,back}.pid` | 简洁模式两个 `swaybg` 实例的 PID 与启动时间 |
| `${XDG_CACHE_HOME:-~/.cache}/bgpicker/daemon.log` | `bgpicker-daemon` 运行日志 |
| `${XDG_CACHE_HOME:-~/.cache}/bgpicker/image-thumbnails/` | 静态壁纸 `1280×672` JPG 缩略图缓存 |
| `${XDG_CACHE_HOME:-~/.cache}/bgpicker/video-thumbnails/` | 动态视频 `1280×672` JPG 缩略图缓存 |
| `${XDG_CACHE_HOME:-~/.cache}/bgpicker/startup-placeholder/` | 高分辨率开机垫图 JPG 缓存（静态与视频封面） |
| `${XDG_CACHE_HOME:-~/.cache}/bgpicker/startup-splash-fg.bin` | 预渲染零解码 `BGPX` XRGB8888 前景启动位图缓存 |
| `${XDG_CACHE_HOME:-~/.cache}/bgpicker/blur/` | 兼容 `simple` 模式与锁屏的离线静态模糊图缓存 |
| `~/.cache/current_swaybg_img` | 指向当前静态兼容模糊图的兼容路径 |
| `${XDG_CACHE_HOME:-~/.cache}/bgpicker/swaybg-front` | 简洁模式前景 `swaybg` 本地 namespace 副本 |
| `${XDG_RUNTIME_DIR:-/tmp}/bgpicker-${WAYLAND_DISPLAY:-wayland-0}.sock` | 守护进程 UNIX IPC 套接字 |
| `${XDG_RUNTIME_DIR:-/tmp}/bgpicker-picker-${WAYLAND_DISPLAY:-wayland-0}.sock` | 按需选择器单实例 UNIX IPC 套接字（退出即删除） |

常用环境变量：
- `BGPICKER_DAEMON` / `BGPICKERCTL` / `BGPICKER_PICKER`：手动指定 `bgpicker-daemon` / `bgpickerctl` / `bgpicker-picker` 可执行文件路径。
- `BGPICKER_SOCKET` / `BGPICKER_PICKER_SOCKET`：覆盖守护进程或选择器 IPC 套接字路径。
- `BGPICKER_USE_QS=1`：强制回退至旧版 Quickshell 选择器面板。
- `BGPICKER_BLUR_SIZE`（默认 `1920x1080`）、`BGPICKER_BLUR_SIGMA`（默认 `20`）：控制异步兼容离线模糊图尺寸与模糊半径。

## 目录结构与开发验证

- **`crates/bgpicker-core`**：XDG 路径与原子状态读写、配置规范化与随机效果解析、视差/几何数学、`niri` IPC 客户端、守护进程与选择器 JSON IPC 协议、媒体目录扫描与缩略图/垫图/`BGPX` 位图缓存工具。
- **`crates/bgpicker-gfx`**：`smithay-client-toolkit` + `wayland-egl` + `glow` 双层渲染器（`bgpicker:wallpaper` / `bgpicker:backdrop`）、`splash` 进程内 pre-EGL `wl_shm` 开机垫图与无闪烁交接、换图着色器（`fade`/`wipe`/`wave`/`grow`/`outer`/`strips`/`curtain`/`bubble`/`flip`/`tiles`/`slice`/`card`/`iris`，含跨模式旧画面 `old_mode_blend` 冻结）、图像空间缓存 3-pass `DualKawaseBlur` 与 `WaitPresented` 上屏同步。
- **`crates/bgpicker-video`**：基于 FFmpeg C FFI（`ffi/ffmpeg_shim.c`）的异步视频解码线程与三缓冲帧池，支持按当前渲染 GPU 自动匹配硬解优先级（NVIDIA EGL 优先 `CUDA`/`NVDEC` -> `VA-API`，核显/Mesa 优先 `VA-API` -> `CUDA`）、帧步调控制、双帧预热与首 4 帧背景预热。
- **`crates/bgpicker-splash`**：兼容独立轻量 `wl_shm` 垫图 CLI（共享 `bgpicker-core` 的 `memfd`/`BGPX` 缓冲逻辑），支持 `--daemon` / `--ready-fd` 及 `BGPICKER_SPLASH` 覆盖测试。
- **`crates/bgpicker-daemon`**：单线程序列化 Actor 状态机、`bgpicker-daemon` 守护进程与 `bgpickerctl` CLI、`inotify` 配置监听与按需选择器拉起。
- **`crates/bgpicker-picker`**：纯 Rust 原生 Wayland 覆盖层面板（`bgpicker:overlay`）：`state.rs` 状态机与弹簧/三次缓动动画、`render.rs` 单通道 SDF 圆角倾斜卡片与控件着色器、`text.rs` 惰性零拷贝 `swash` + `mmap` HiDPI 中英文字形图集、`thumbs.rs` 有界异步 LRU 缩略图与 1.5s 原图放大缓存、`wayland.rs`/`ipc.rs` 单实例事件循环与守护进程桥接。
- **脚本与归档（`legacy/`）**：`deploy.sh` 与 `uninstall.sh` 负责新机器从零部署与彻底清除；`bgpicker.sh`、`bgpicker_stats.sh`、`simple_wallpaper.sh` 与 `prepare_wallpaper.sh` 提供便捷 CLI、资源监控及双 `swaybg` 简洁模式支持；早期 QML 前端（`legacy/qml/`）、Qt6 原生插件（`legacy/native/`）、`.qsb` 着色器（`legacy/shaders/`）与旧 Python 脚本（`legacy/python/`）均已归档至 `legacy/`（设置 `BGPICKER_USE_QS=1` 时仍可回退启动 `legacy/qml/`）。

本地验证命令：

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash -n deploy.sh uninstall.sh bgpicker.sh bgpicker_stats.sh simple_wallpaper.sh prepare_wallpaper.sh
python3 -m unittest discover -s tests -v
```

详细版本演进与各阶段优化记录见 `UPDATES.md`。

## 未来优化方向

1. **进一步降低内存、显存与功耗占用**
   - **视频真零拷贝 DMA-BUF / EGLImage 管线**：让 VA-API / NVDEC 硬件解码帧直接导出为 EGLImage/GL 纹理，跳过 CPU 拷贝与多缓冲内存占用，降低动态壁纸的 CPU/显存带宽和笔记本续航消耗。
   - **静态壁纸显存精细化管理**：结合目标显示器物理分辨率与视差缩放上限裁剪纹理上传尺寸，并在空闲期自动触发温和缓存收缩，进一步压缩 `bgpicker-daemon` 的常驻 PSS 与 VRAM。
   - **息屏 / 锁屏 / 全屏遮挡自动休眠**：监听合成器窗口遮挡与输出休眠状态，在桌面完全不可见时暂停视频解码和帧回调，减少无意义功耗。
   - **面板冷启动与峰值内存优化**：进一步收敛 `bgpicker-picker` 首屏缩略图解码并发与解码池复用，缩短按需拉起耗时并降低展开期瞬时显存峰值。
2. **新增更多壁纸切换动画与动效曲线**
   - **扩充 GPU 转场着色器库**：在 `bgpicker-gfx` 中增加百叶窗（blinds）、方向推拉/视差滑动（push / slide）、毛玻璃渐融（blur dissolve）、菱形/像素网格展开、噪声场水墨/流体扩散等更多风格化转场效果。
   - **可定制缓动与分场景策略**：支持在配置中自定义转场贝塞尔曲线，以及为“静态↔静态”“静态↔视频”“视频↔视频”分别设定不同过渡效果或时长。
3. **提升面板视觉美观度与交互质感**
   - **卡片质感与景深层次**：为倾斜卡片增加细腻的高光描边、柔和投影、居中卡片微弱流光与更自然的近大远小景深过渡；并可为面板背景提供轻量级实时模糊蒙层。
   - **壁纸动态取色（Material / 自适应强调色）**：自动提取当前壁纸主色调，让底部滑块胶囊、聚焦边框与搜索框高亮随桌面主题自然融合。
   - **更精致的搜索与卡片信息呈现**：支持实时显示搜索命中计数、无匹配空状态动画、拼音/模糊匹配，以及在卡片角落可选显示精简文件名、分辨率或视频标识角标。
   - **面板外观可配置化**：通过 `settings.json` 直接调整卡片尺寸、倾斜角度、圆角、放大倍率、动画时长与强调色，无需重新编译。
4. **多显示器独立壁纸与跨屏模式**
   - 支持按输出名称（如笔记本内屏与外接显示器）独立配置壁纸、视频与视差开关，并探索超宽跨屏拼接壁纸模式。
5. **壁纸收藏、分组与智能自动轮换**
   - 支持在面板内一键收藏/置顶壁纸、按子目录或标签切换图库分组，以及定时自动换图或随日出/日落、浅色/深色模式自动联动切换。
6. **内置轻量设置抽屉与桌面生态钩子**
   - 在面板内增加可折叠的实时调参入口（视差倍率、模糊强度、转场时长所见即所得），并提供换图后自定义 Hook 回调，方便与锁屏、状态栏及配色生成工具无缝联动。

## 来源

轮播灵感基于 [motor-dev/wallpaperCarousel](https://github.com/motor-dev/wallpaperCarousel)。视差交互参考 [StatIndet/quickshell](https://github.com/StatIndet/quickshell)。可选回退前端使用 [Quickshell](https://quickshell.org/)，原生渲染与合成器交互基于 [niri IPC](https://niri-wm.github.io/niri/IPC.html)、`smithay-client-toolkit` 与 `zwlr-layer-shell-v1`。
