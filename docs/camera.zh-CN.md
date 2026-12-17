# USB 视频：把画面变成系统摄像头

[← README](../README.md)

**在哪台电脑上选摄像头，就在哪台电脑上运行 `airhand-dock camera`。** 它把标准输入
里的视频变成 UVC 摄像头，不负责打开物理摄像头、采集屏幕或建立远控连接。下面用
FFmpeg 和 SSH 演示两个方向，不需要 OBS 插件，也不需要修改 Airhand 主程序。

## 先试本机

Windows 接收端需要安装 [usbip-win2](https://github.com/vadimgrn/usbip-win2/releases)。
Linux 接收端要有 `vhci-hcd` 和 `uvcvideo`，加载模块后用 root 运行 dock；`uinput` 不能模拟摄像头。

在仓库根目录构建、检查驱动、显示一分钟的动态彩条：

```powershell
cargo build --release -p airhand-dock-cli
.\target\release\airhand-dock.exe status
.\target\release\airhand-dock.exe demo --camera --seconds 60
```

OBS → 来源 → ＋ → **视频采集设备**（Linux 选 V4L2）→ `airhand-dock Demo Camera`。
分辨率和帧率用“设备默认值”。第一次插入时系统要几秒钟才会列出设备。若无画面，
检查系统摄像头权限、其他软件是否正在独占摄像头，以及程序是否仍在运行。

## 远程桌面 → 本机 OBS

下面的命令用 **cmd.exe** 或 PowerShell **7.4+** 执行。Windows PowerShell 5.1 会把二进制管道当成文本。
确保相应机器的 `ffmpeg`、`ssh` 和 `airhand-dock` 在 PATH 中。跨机器的例子只向
已授权的目标发送视频，接收端需要可用的 SSH 服务，先用 `ssh 用户@地址` 确认能登录。

**已有远程视频流**：在本机将地址换成自己的视频源，解码后直接送 NV12，不再压成 JPEG：

```bat
ffmpeg -i rtsp://server/screen -an -vf scale=1920:1080,fps=60 -pix_fmt nv12 -f rawvideo - | airhand-dock camera --format nv12 --size 1920x1080 --fps 60 --name AirhandScreen --serial SCREEN1
```

**要直接共享一台 Windows 电脑的屏幕**：在那台电脑的交互桌面上运行下列命令，
把 `user@obs-pc` 换成本机 SSH 地址。这会共享整个屏幕。只想共享一个窗口时，
把 `-i desktop` 换成 `-i title="窗口标题"`。本机 OBS 选择 `AirhandScreen`。

```bat
ffmpeg -f gdigrab -framerate 30 -i desktop -an -vf scale=1280:720 -pix_fmt yuvj420p -c:v mjpeg -q:v 5 -f mjpeg - | ssh -T user@obs-pc "airhand-dock camera --name AirhandScreen --serial SCREEN1"
```

## 本地摄像头 → 远程被控端的会议软件

在本机 Windows 上找摄像头名称和支持的模式：

```bat
ffmpeg -hide_banner -list_devices true -f dshow -i dummy
ffmpeg -hide_banner -list_options true -f dshow -i video="My Webcam"
```

若支持 `mjpeg`、1280×720、30 fps，直接转发原始 JPEG，不解码也不重编码：

```bat
ffmpeg -f dshow -video_size 1280x720 -framerate 30 -vcodec mjpeg -i video="My Webcam" -an -c:v copy -f mjpeg - | ssh -T user@controlled-pc "airhand-dock camera --name AirhandCamera --serial CAMERA1"
```

不支持这个模式时，可改用 FFmpeg 转成匹配的格式：

```bat
ffmpeg -f dshow -i video="My Webcam" -an -vf scale=1280:720,fps=30 -pix_fmt yuvj420p -c:v mjpeg -q:v 5 -f mjpeg - | ssh -T user@controlled-pc "airhand-dock camera --name AirhandCamera --serial CAMERA1"
```

在被控端的会议软件中选 `AirhandCamera`。这是一台系统设备，其他有权限的软件也能读取。
**停止共享时结束发送，关闭输入管道**，接收端会拔掉设备。仅暂停发送而不断开时，
会重复最后一帧，适用于静止桌面。摄像头不带音频，需要声音时单独接入虚拟麦克风。

## 性能与接入

- 每次插入只公布一种格式、尺寸和帧率。默认是 1280×720、30 fps、MJPEG。
  `nv12` 和 `yuy2` 必须逐行紧密排列；`yuy2` 在 FFmpeg 中叫 `yuyv422`。
  各摄像头使用不同的 `--serial`，方便系统和应用记住选择。
- SSH 示例适合局域网。不要通过公网裸露 USB/IP 端口。跨公网优先复用已有的加密视频会话：
  网络上传 H.264/HEVC 等压缩视频，**收到后**解码成 NV12 再交给本机 dock，而不是通过
  网络传原始像素。1080p60 的 NV12 每秒约 187 MB。
- 集成 Airhand 时，控制端把已解码的远程桌面交给本机 `Camera`；相反方向由被控端
  `Camera` 接收控制端授权发送的摄像头帧。Rust 的 `swap_frame` 交换 `Vec` 所有权，
  消费者慢时只保留最新待发帧。参见[集成说明](integration.md#video-in-either-direction)。
