# 实现与验证

本预览版从 [HD820 5.1 助手 v3.5.0](https://github.com/MoriAss/hd820-5.1-assistant/tree/afcf43631683db2d2a22f17e621612670b60cdaf) 的用户态功能迁移而来。工作区包含一个 Rust 可执行程序和三个库，无需旧版 EXE 或 .NET。AC3 编码由独立 FFmpeg 进程完成。Windows 端点默认角色依赖未公开的 IPolicyConfig 接口，系统更新后需要重测。

## 代码入口

| 位置 | 职责 |
| --- | --- |
| `src/main.rs`、`platform.rs` | 版本专用 IPC、兼容 3.5.0 的音频互斥、任务计划程序 COM、命令行 |
| `src/app.rs` | 单一控制线程处理开始、取消、等待、结束和异常。界面通过队列发送事件，读取快照 |
| `src/config.rs`、`route.rs` | 偏好备份、端口匹配和游戏/媒体分角色恢复。切换前先写入记录，恢复后逐项解除标记 |
| `src/engine.rs`、`stability.rs` | 采集、编码、播放生命周期，时钟校准、缓冲保护、停滞监测与限次重试 |
| `src/trace.rs` | 收集匿名时序样本，在控制线程合并相邻异常，输出有界 JSONL 日志 |
| `crates/audio` | 无 unsafe 的音频处理、六路电平、低音管理、重采样、编码子进程与有界队列 |
| `crates/wasapi` | Win32 COM、设备变更、事件采集、MMCSS、独占输出、默认设备策略 |
| `crates/ui` | Win32/GDI 控件、托盘、缩放、滚动和电平绘制 |

### 音频路径

1. 只接受 48 kHz 的 Voicemeeter 入口，支持标准 5.1 的 0x3F / 0x60F 和 7.1 的 0x63F。输入可用 16/24/32 位整数或 Float32。虚拟入口由静音共享流维持时钟。三个连续的事件等待超时会转为轮询。
2. 采集线程重用工作区，依次做映射、增益、低音、电平和小幅连续重采样。输出顺序为 FL、FR、FC、LFE、左环绕、右环绕。软件估算排队量由接受的 PCM 帧、丢弃量、已写入的真实音频包和硬件 padding 推导。真实音频包计数与 padding 以同一个 64 位原子值发布。
3. FFmpeg 的输入、输出与错误管道分别工作。PCM 队列上限 96 ms。FPS 模式拥塞时可丢弃旧的完整帧，标准模式报告积压。AC3 队列的上限为 FPS 四包、标准八包。计数器分别记录发生的损失。
4. 每个 IEC 61937 包 6144 字节，含 1536 个载波帧，时长 32 ms。输出前检查载波、同步字、编码大小和尾部填充。在已有声音后，余量超过 10 ms 就先等迟到的包。即将耗尽时才补入内嵌的合法 AC3 静音包。
5. FPS 平时在剩余 20 ms 时补包。输出轮询间隔达到 8 ms 或余量不超过 12 ms 时，阈值最多升到 40 ms，保护 1.5 秒。间隔达到 14 ms 或余量不超过 8 ms 时，保护延长至 12 秒。预警不会缩短已有的保护期，始终保留一个完整包的可写空间。软件时钟目标为 FPS 96 ms、标准 160 ms。数值不能代替端到端延迟测量。
6. 采集仍首选事件，独占输出继续逐个检查完整的 IEC 61937 包是否可写。80 ms 硬件缓冲无法被 32 ms 载波包整除。输出使用一次性相对高精度计时器，一般请求等待 2 ms，等候迟包且余量不超过 20 ms 时请求 1 ms。系统调度决定实际唤醒间隔。失败时退回普通等待。实时管道的写入、读取线程分别申请 MMCSS Audio / High，离线编码和 stderr 线程保持普通调度。

### 如何读异常记录

输出线程约每 10 ms 采样一次，遇到写包或较长间隔时加采。只用有界队列尝试发送数值快照。队列满时跳过诊断样本，累计到 `TraceMissedSamples`。控制线程保存最多 1 秒的前史和最后一次触发后约半秒的样本。持续异常按 2 秒或 512 条样本分段。故障、正常停止会提前收尾。程序崩溃或驱动卡死时，未写出的最后一段可能丢失。

- `unix_ms` 是第一处异常的估算 Unix 毫秒时间，基于会话启动时的系统时钟。`first_ms`、`last_ms` 和样本 `ms` 是会话内单调时间。跨线程指标有采样误差。以 `reasons` 为线索，结合计数增量、设备事件和实际听感判断。
- `pad_before`、`pad_after`、`threshold` 是载波帧数，除以 48 得毫秒。`pcm_queued`、`pcm_writing` 和 `pcm_in_encoder` 分别是等待写入、正在写入和估计已写入但未产包的帧数。`pending` 是已编码待送出的包数。输入电平标记为空说明读数过期或尚未更新，不能据此推断功放是否发声。
- 编码管道从首包后 500 ms 开始测量，结束冲刷不计。单次写入至少 32 ms 计为慢写。连续两包间隔至少 64 ms 且足够一包的 PCM 已写入至少 32 ms，才计为出包慢。采集间隔达到 25 ms、输出间隔达到 14 ms、采集等候超时、间断、补静音、耗尽、丢包、丢帧和会话故障也可触发记录。累计指标可能重叠。
- `IncidentWindows` 只统计已保存的组数。`IncidentWriteFailures` 表示保存失败次数。每份日志最大 4 MiB，轮转保留 `incidents.previous.jsonl`。日常时序记录不含声音、设备编号或文件路径。

### FFmpeg 9.x 的分批读取

在 48 kHz 裸 PCM 输入下，部分新版 FFmpeg 会积攒约 4096 帧才读取，连续几包同时交付后出现约 85 ms 的间隔。仅修改管道的 blocksize 无法决定解复用器的包长。

编码器用 8000 作为裸流解复用阶段的标称速率，促使它小批量取数。紧接着使用 `asetrate=48000` 恢复正确的时间基，之后才进入 AC3 编码。实际送入的始终是每秒 48000 帧的 Float32 数据。该滤镜仅修改速率标签，不会降采样或插值。时钟同步使用独立的微量重采样器。

测试要求在只送入 80 ms PCM 且尚未关闭输入时就能取到两个完整编码包。另用相同版本的 FFmpeg 按正常 48 kHz 设置独立编码，核对输出字节，并对整套声道信号做解码检查。自编译 FFmpeg 需要包含 asetrate 滤镜。

### 断开与恢复

输出停滞 2.4 秒、采集停滞 3.4 秒、采集正常但编码停滞 2.4 秒，或两个约 6 秒的统计窗口持续严重损失时，控制线程会结束当前会话。观察间隔超过 3 秒时放弃旧窗口，避免休眠唤醒时误报。`0x80004005`、`0x88890004` 等可恢复的音频错误进入同一套限次重连逻辑。

旧会话内的线程和编码器退出后才能重新开流。释放超过 8 秒时禁止自动重开。明确退出且驱动持续无法释放时，在尝试恢复路由后以退出码 2 结束本进程。未完成的路由记录留供下次恢复。

重新连接需要两次相隔至少 650 ms 的一致观察。校验端点 ID、USB 硬件标识、驱动区段、接口及类型。在打开独占设备前再校验一次。只把已工作过的端口记入配置。发生用户改路由、记录冲突或无法可靠判断时，保留用户选择。

## 构建

在 Windows x64 使用 Rust stable 和 PowerShell 7。本次使用 Rust 1.100.1 的 x86_64-pc-windows-gnu 目标及 GNU binutils，需要可用的 `as.exe` 和 `dlltool.exe`。打包脚本使用 Python 3.10+ 标准库，给未签名的独立副本嵌入图标、程序清单和版本资源。请使用新的输出目录。

```powershell
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --release
./tools/build.ps1 -OutDir ./outputs/win-x64
```

首次构建需要能访问 crates.io。发布前核对锁文件、版本号和第三方声明。不要将工作机的设置、任务定义、日志、音频或设备 ID 放进分发包。

## 复测

- 上面的默认测试不打开物理声卡。额外的 ignored 测试需要可信 FFmpeg 和已配置的唯一 Voicemeeter 入口。它们会短时读取虚拟回放流，只统计帧，不保存真实音频，不调用物理播放或切换默认设备。
- 将 `HD820_FFMPEG` 设为本机 FFmpeg 的完整路径。`HD820_LAB_SECONDS` 可设置虚拟入口到模拟接收端的测试时长，范围 3 至 600 秒。冻结输出测试主动制造排队和丢包，以检查能否检测故障并停止，不能把这部分数据混入正常播放统计。

```powershell
$env:HD820_FFMPEG = (Get-Command ffmpeg.exe).Source
$env:HD820_LAB_SECONDS = '60'
cargo test --locked --workspace --release -- --include-ignored --test-threads=1 --nocapture
$exe = './outputs/win-x64/HD820-Rust.exe'
$p = Start-Process -FilePath $exe -ArgumentList '--verify-offline' -WindowStyle Hidden -PassThru -Wait
if ($p.ExitCode) { throw 'Offline encode failed' }
python tools/check_channels.py $env:HD820_FFMPEG ./outputs/win-x64/logs/offline.spdif
```

`--verify-offline` 用合成信号分别激励六路，频率为 440、554、659、60、784、988 Hz。每路 32 包，加上编码器可能额外冲刷的一包，共 192 或 193 包。Python 脚本检查载波、解码、每路频率、幅度、纯度、隔离和静音段。`--verify-chain` 会真实发声并保存声音，和离线测试分开。

真机验收仍需连接功放，在低音量下逐路试听，测试原 USB 口拔插、换到已确认和未确认的口、等待中改默认设备、负载下播放、睡眠唤醒和登录任务。建议记录听到卡顿的时刻，与日志、设备事件、功放指示灯交叉核对。
