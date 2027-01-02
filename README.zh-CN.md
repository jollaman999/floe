<p align="center">
  <img src="assets/floe.svg" alt="Floe 图标：光标从一块浮冰跳到另一块浮冰" width="200" />
</p>

<h1 align="center">Floe</h1>

<p align="center">为高轮询率鼠标打造的低延迟、像素级精确的 KVM。</p>

<p align="center"><a href="README.md">English</a> | <a href="README.ko.md">한국어</a> | <a href="README.ja.md">日本語</a> | 简体中文</p>

<p align="center">
  <a href="https://github.com/jollaman999/floe/releases/latest"><img src="https://img.shields.io/github/v/release/jollaman999/floe?color=0969da" alt="Latest release" /></a>
  <a href="https://github.com/jollaman999/homebrew-floe"><img src="https://img.shields.io/badge/Homebrew-jollaman999%2Ffloe-2da44e?logo=homebrew&logoColor=white" alt="Homebrew tap" /></a>
  <a href="https://github.com/jollaman999/scoop-floe"><img src="https://img.shields.io/scoop/v/floe?bucket=https%3A%2F%2Fgithub.com%2Fjollaman999%2Fscoop-floe&label=Scoop&color=0284c7" alt="Scoop bucket" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/jollaman999/floe?color=1a7f37" alt="License" /></a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/kvm.zh-CN-0.4.2-dark.gif" />
    <img src="docs/kvm.zh-CN-0.4.2.gif" alt="一套鼠标键盘从 Windows 电脑延伸到 Ubuntu（GNOME）电脑和接在它旁边的 Mac（macOS 26）。在设置窗口中添加 Mac 并放到 Ubuntu 旁边，切换布局方案后再切回。在 Windows 上复制的文字粘贴到 Ubuntu 和 Mac，用服务器的键盘在两边输入，把图片粘贴到两边，再把文件拖到两边。接着给 Ubuntu 接上第二台显示器，设置窗口立刻画出两台，光标穿过 Ubuntu 的两台显示器到 Mac 再回来。在设置窗口中拆分 Ubuntu，让服务器位于它的两台显示器之间，再在两边的显示器和 Mac 上演示文字、输入、图片和文件" width="900" />
  </picture>
</p>

**Floe 让多台电脑共用一套鼠标和键盘。** 把光标移出屏幕边缘，它就进入相邻的电脑，
键盘也跟过去。电脑之间可以复制粘贴，也可以直接拖动文件。

Floe 为每秒上报 1000 次及以上的鼠标而设计。每次移动都立即发出，不会攒起来批量发送。

服务端和客户端支持以下环境：

- Windows 10、11。
- Wayland 下的 Linux：GNOME 46 及以上（Ubuntu 24.04 及以上）、KDE Plasma 6.1 及以上。
  剪贴板要求客户端为 Plasma 6.6 及以上、服务端为 6.7 及以上。GNOME 45 需要在权限
  对话框中取消勾选“记住此选择”。Ubuntu 22.04 等更旧的 GNOME 请登录 X11 会话
  （“Ubuntu on Xorg”）。
- wlroots 桌面（Sway、Hyprland 等）上的 Linux，无需额外设置。已在 Sway 上测试，
  并在 Hyprland 上测试了客户端。
- Linux X11 会话（Xfce、Cinnamon、MATE 等）。已在虚拟 X 显示上测试。
- macOS（Apple 芯片和 Intel），可作服务端也可作客户端。已在 macOS 15 和 26 上测试。
  需要辅助功能权限，服务端还需要输入监控权限。

一个服务端可以同时连接多个客户端。Floe 使用自己的协议，不能与 Synergy、Deskflow、
Input Leap 混用。

## 名字的由来

floe 在英语中指海上的浮冰。把每台电脑比作一块浮冰，光标就在浮冰之间顺畅地来回
穿梭，图标画的也是这一幕。名字很短，作为命令输入也很方便。

## 有何不同

| | Floe | Deskflow | Input Leap | Lan Mouse | Mouse Without Borders | Synergy | Logitech Flow |
|---|---|---|---|---|---|---|---|
| 工作方式 | 鼠标始终连接在一台电脑上，由这台电脑通过网络发送输入 | 相同 | 相同 | 相同 | 相同 | 相同 | 鼠标与每台电脑分别配对，光标越过边缘时切换鼠标的无线连接（按罗技的数据为 300 ms 到 2 秒以上） |
| Windows | 支持 | 支持 | 支持 | 支持 | 支持 | 支持 | 支持 |
| macOS | 支持 | 支持 | 支持 | 支持 | 不支持 | 支持 | 支持 |
| X11 上的 Linux | 支持 | 支持 | 支持 | 仅接收端 | 不支持 | 支持 | 不支持 |
| Wayland 上的 Linux | GNOME 45+、KDE Plasma 6.1+、wlroots | GNOME 46+、KDE Plasma 6.1+ | 支持 | GNOME 45+、KDE Plasma 6.1+、wlroots | 不支持 | GNOME 46+、KDE Plasma 6.1+ | 不支持 |
| 光标延迟，1000 Hz 中位数：干净网络 / 1% 丢包 | 0.22 / 1.88 ms | 0.42 / 2.91 ms | 0.41 / 2.93 ms | 4.23 / 8.35 ms | 0.54 / 2.64 ms（虚拟机之间，见下文） | 未测量 | 未测量（见下文） |
| 剪贴板 | 文本、图片 | 文本、图片 | 文本、图片 | 无 | 文本、图片 | 文本、图片 | 文本、图片 |
| 文件 | 复制粘贴，或拖过屏幕边缘 | 无 | 拖放（Windows、macOS） | 无 | 仅单个文件：复制（最大 100 MB）或拖放 | Synergy 4 Plus、Max | 复制粘贴 |
| 加密 | 两台电脑的 CPU 都支持 AES 加速时用 AES-256-GCM，否则用 ChaCha20-Poly1305，始终开启 | TLS 1.2 及以上（AES-256-GCM），默认开启 | TLS（AES-256-GCM），默认开启 | DTLS 1.2（AES-128-GCM），始终开启 | AES-256-GCM，始终开启 | Synergy 3 Plus、Max 提供 TLS 1.2 及以上（AES-256-GCM） | 加密（未说明算法） |
| 如何确认对方电脑 | 配对密钥（CPace）加服务端自己的密钥 | 证书指纹 | 证书指纹 | 接收端校验发送端的证书指纹 | 共享安全密钥 | 证书指纹，以两边屏幕上的代码核对 | 在网络中查找与同一只鼠标配对的电脑 |
| 许可证、价格 | Apache-2.0，免费 | GPL-2.0，免费 | GPL-2.0，免费 | GPL-3.0，免费 | MIT，免费（PowerToys 的一部分） | 付费：Synergy 3 起价 $49，一次性购买 | 免费应用（Logi Options+），需要支持 Flow 的罗技鼠标 |

- 2027 年 1 月对照 Floe 0.5.0、Deskflow 1.27.0、Input Leap 3.0.3、Lan Mouse
  0.12.0、PowerToys 0.103 以及 Synergy 和罗技官网，根据各项目的 README、文档和源代码核实。
  Synergy 一列除非注明其他版本，均指 Synergy 3。Input Leap 的仓库已归档，
  Synergy 4 处于抢先体验阶段。
- 延迟与下方图表是同一次测量，第二个数是 1% 丢包加 2 ms 抖动时的结果。
  Input Leap 测的是 3.0.2，是此前在相同条件下测的。Synergy 未测量。
- Mouse Without Borders 只能在 Windows 电脑之间使用，因此在两台 Windows 11
  虚拟机之间测量。同样条件下，1000 Hz 时 Floe 为 0.37 / 2.04 ms，Deskflow 为
  0.83 / 3.40 ms。125 Hz 时，干净网络下 Floe 最低（0.44 ms，Mouse Without
  Borders 为 0.79 ms），有丢包时 Mouse Without Borders 最低（2.05 ms，Floe 为
  2.51 ms）。这些数值只宜相互比较。
- Logitech Flow 通过罗技的 Easy-Switch 把鼠标本身切换到另一台电脑。网络只用于查找
  电脑、切换以及传输复制的内容。切换之后鼠标直接与那台电脑通信，因此这里测量的
  延迟（通过网络发送每次移动所需的时间）不适用于它。等待发生在光标
  越过边缘时：鼠标要断开与一台电脑的连接，再连接另一台，在此期间光标停住不动。
  罗技给出的重新连接时间是
  [蓝牙超过 2 秒，Logi Bolt 接收器 300 ms](https://www.logitech.com/content/dam/logitech/en/business/pdf/logi-bolt-usb-c-receiver-whitepaper.pdf)，
  我们没有测量。最多支持三台电脑，在登录界面不能使用。
- Deskflow、Input Leap 和 Synergy 把加密算法交给 OpenSSL 选择；两台电脑都支持
  TLS 1.3 时，OpenSSL 选用 AES-256-GCM。
- Wayland 上的剪贴板：Floe 要求客户端为 KDE Plasma 6.6 及以上、服务端为 6.7 及以上，
  GNOME 50 及以下的服务端没有剪贴板。Deskflow 需要 GNOME 50+ 或 KDE Plasma 6.7.1+，
  Input Leap 不支持，Synergy 3 从 3.7.1 开始支持。
- 因未能在所有工具上核实而未列入表格的项：1000 Hz 鼠标的每次移动是否单独发送，
  以及能否把客户端的显示器分放在服务端两侧。Floe 两者都支持。

与 Deskflow 和 Lan Mouse 更详细的对比：

| | Floe | Deskflow（及基于它的 Synergy） | Lan Mouse |
|---|---|---|---|
| 光标移动 | UDP，每次发送新位置；迟到或丢失的包不拖住后面 | TCP；一个包迟到，后面的移动都要等 | UDP（DTLS），每次发送位移（step）；丢包的位移就此丢失 |
| 按键、按钮 | 独立的 TCP 连接，同时也走 UDP，先到的生效；丢包时不用等待，不丢键也不重复 | TCP，与移动共用连接 | UDP，与移动共用通道，不重传 |
| 加密 | 两台电脑的 CPU 都支持 AES 加速时用 AES-256-GCM，否则用 ChaCha20-Poly1305，始终开启 | TLS 1.2 及以上（AES-256-GCM），默认开启 | DTLS 1.2（AES-128-GCM），始终开启 |
| 如何确认对方电脑 | 配对密钥（CPace）加服务端自己的密钥 | 证书指纹 | 接收端校验发送端的证书指纹；发送端不校验接收端 |
| 剪贴板 | 文本、HTML、图片，双向 | 文本、HTML、图片；Wayland 上仅在门户允许时支持文本和图片 | 无 |
| 复制的密码 | 标记为机密的不发送 | 不处理 | 无 |
| 文件 | 复制粘贴，或拖过屏幕边缘 | Deskflow 没有；Synergy 4（付费档） | 无 |
| Wayland 上的 Linux | GNOME 45+、KDE Plasma 6.1+、wlroots，服务端和客户端 | GNOME 46+、KDE Plasma 6.1+；wlroots 上没有服务端 | GNOME 45+、KDE Plasma 6.1+、wlroots |
| X11 上的 Linux | 服务端和客户端 | 服务端和客户端 | 仅接收端 |
| 屏幕布局 | 按实际桌面拖动摆放（错开或尺寸不同也行）；客户端之间也可相邻 | 屏幕彼此环绕 | 每个客户端位于左、右、上或下 |
| 许可证 | Apache-2.0 | GPL-2.0（Synergy：商业） | GPL-3.0 |

2027 年 1 月对照 Deskflow v1.27.0、Lan Mouse v0.12.0 的源代码核实。Synergy 是
Deskflow 的商业构建。

### 光标延迟

<p align="center"><img src="docs/latency-windows.svg" alt="从 Windows 11 服务端到 Ubuntu 26.04 GNOME 客户端，Floe、Deskflow 和 Lan Mouse 的光标延迟：1000 Hz 和 125 Hz 鼠标，干净网络、1% 丢包加 2 ms 抖动" width="860" /></p>

从 Windows 11 服务端测到 2.5 Gbit 有线局域网上的 Ubuntu 26.04 GNOME（Wayland）
客户端。四种条件下，Floe 的中位数和第 99 百分位数都最低。Lan Mouse 0.12.0 用 raw
input 读取鼠标，而 Windows 11 每秒最多只向后台程序传递 125 次，因此即使使用 1000 Hz
鼠标，光标也是每 8 毫秒移动一次。

## 主要功能

- 越过屏幕边缘切换，再移回来。在服务端按 Scroll Lock，光标立即回来（Mac 上按 F14）。
- 如果光标常常误越边缘，可以设为仅在按住按键（Ctrl、Alt、Shift 或自定义组合）时越过，
  或仅用快捷键切换。快捷键也可以把光标直接移到下一个屏幕。
- 按屏幕在桌上的实际位置摆放：高一点、低一点、尺寸不同或错开一半都行。光标从边缘
  对齐的位置过去。
- 同时使用多个客户端，可以放在服务端旁边，也可以放在另一个客户端旁边。
- 有多台显示器的客户端可以分放在服务端两侧：按桌面上的摆放，左边的显示器放在服务端
  左侧，右边的放在右侧。
- 按物理按键原样发送，每台电脑用自己的键盘布局输入。韩文的韩/英键和汉字键也可用。
  在 Mac 客户端上，韩/英键在韩文输入法（在系统设置 > 键盘 > 输入法中添加）和英文
  输入法之间切换，汉字键像 Option-Return 一样列出汉字候选。
- 剪贴板：文本、HTML 和图片双向互通。密码管理器标记为机密的密码（KeePassXC、
  Bitwarden 桌面版、Chrome 和 Firefox 的密码管理器）以及 Chrome、Firefox 无痕窗口中
  复制的内容不发送。复制的一端清空剪贴板后，另一端也随之清空。
- 文件和文件夹：在文件管理器之间复制粘贴，或拖过屏幕边缘，任意两台电脑之间都行。
  大小只受接收方剩余空间限制，用 SHA-256 校验。修改时间与原文件相同，执行权限仅在
  Linux 与 macOS 之间保留。
- 服务端锁定时，光标留在服务端。
- 通过远程会话（远程桌面、xrdp、SSH X 转发、macOS 屏幕共享）使用时暂停，并提示一次。
- 连接断开时，按住的按键和按钮会松开，客户端自动重连。
- 设置窗口和托盘图标支持八种语言和浅色、深色外观。更改立即生效。

## 快速开始

1. 从[最新发布](https://github.com/jollaman999/floe/releases/latest)为每台电脑下载对应的
   程序：

   | 系统 | 文件 |
   |---|---|
   | Windows 10 和 11（x86_64） | `floe-windows-x86_64.exe` |
   | Linux x86_64（glibc 2.31 或更高版本） | `floe-linux-x86_64` |
   | Windows 11 on Arm（ARM64） | `floe-windows-aarch64.exe` |
   | Linux ARM64（glibc 2.31 或更高版本） | `floe-linux-aarch64` |
   | Apple 芯片的 macOS | `floe-macos-aarch64.app.zip`（Floe.app） |
   | Intel 的 macOS | `floe-macos-x86_64.app.zip`（Floe.app） |
   | Ubuntu、Debian（x86_64） | `floe_X.Y.Z_amd64.deb` |
   | RHEL 9+、Rocky Linux 9+、Fedora、openSUSE（x86_64） | `floe-X.Y.Z-1.x86_64.rpm` |
   | Ubuntu、Debian（ARM64） | `floe_X.Y.Z_arm64.deb` |
   | RHEL 9+、Rocky Linux 9+、Fedora、openSUSE（ARM64） | `floe-X.Y.Z-1.aarch64.rpm` |

   每台电脑请使用相同版本。发布页的 `SHA256SUMS` 列出了校验和。

   在 Linux 最小化安装的桌面上，如果 `floe-linux-x86_64`（或 `floe-linux-aarch64`）的窗口打不开，请安装 X11、
   OpenGL 库，例如 Ubuntu 上
   `sudo apt install libx11-xcb1 libxcursor1 libxi6 libgl1 libegl1`。
   无需安装 libxkbcommon 和 libxkbcommon-x11：系统中没有时，Floe 会使用自带的版本。
   `.deb` 和 `.rpm` 会一并安装所有这些库。

   也可以用包管理器安装，之后把下文中的文件名换成 `floe`：

   | 系统 | 命令 |
   |---|---|
   | macOS、Linux x86_64 和 ARM64（[Homebrew](https://brew.sh)） | `brew install jollaman999/floe/floe` |
   | Windows（[Scoop](https://scoop.sh)） | `scoop bucket add floe https://github.com/jollaman999/scoop-floe`，然后 `scoop install floe` |
   | Ubuntu、Debian（上面的 `.deb`） | `sudo apt install ./floe_X.Y.Z_amd64.deb` |
   | RHEL 9+、Rocky Linux 9+、Fedora（上面的 `.rpm`） | `sudo dnf install ./floe-X.Y.Z-1.x86_64.rpm` |
   | openSUSE（上面的 `.rpm`） | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.x86_64.rpm` |
   | ARM64 的 Ubuntu、Debian | `sudo apt install ./floe_X.Y.Z_arm64.deb` |
   | ARM64 的 RHEL 9+、Rocky Linux 9+、Fedora | `sudo dnf install ./floe-X.Y.Z-1.aarch64.rpm` |
   | ARM64 的 openSUSE | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.aarch64.rpm` |

2. 运行：

   - Windows：双击 `.exe` 文件。通过 Scoop 安装时无需另外运行：安装完成后 Floe 会立即启动，
     并出现在开始菜单的 **Scoop Apps** 中。
   - Linux：加上可执行权限，在终端中运行（在文件管理器中双击可能无法运行）：

     ```sh
     chmod +x floe-linux-x86_64
     ./floe-linux-x86_64
     ```

   - macOS：最简单的是用 [Homebrew](https://brew.sh)：

     ```sh
     brew install jollaman999/floe/floe
     floe
     ```

     不用 Homebrew 的话，解压 Floe.app，去掉浏览器加上的隔离属性，然后在终端中运行：

     ```sh
     ditto -x -k floe-macos-aarch64.app.zip .
     xattr -dr com.apple.quarantine Floe.app
     ./Floe.app/Contents/MacOS/floe
     ```

     - Floe 有签名，但没有经过 Apple 公证（公证需要 Apple Developer ID），所以带着
       隔离属性时，即使双击 macOS 也不会启动它。Homebrew 不会加隔离属性。
     - Intel Mac 上的文件是 `floe-macos-x86_64.app.zip`。
     - 如果 Safari 已经解压好了，从 `xattr` 那一行开始。
     - 用 `curl` 下载的文件没有隔离属性，`No such xattr` 可以忽略。

3. 设置窗口会打开：

   - 在**连接**标签页中，插着鼠标的那台选**服务器**，其他电脑选**客户端**。
   - 同一标签页的**配对**：在服务端点**新建**和**复制**，然后粘贴到每台客户端上。
   - 在客户端上，还要在这里填写服务端地址和这块屏幕的名称（留空时用主机名）。
   - 在服务端的**屏幕**标签页中：把每个客户端的方框拖到光标离开时经过的边缘旁边。

   更改会自动保存并立即生效。所需的值填好后，Floe 会带着托盘图标启动。

4. 在**程序**标签页中点击**安装**按钮。Floe 会被复制到固定位置并立即启动，此后每次登录时
   也会启动（可以用**登录时启动**关闭）。根据系统，还会询问：

   - Windows 服务端：UAC 询问一次是否让 Floe 通过防火墙，再询问一次是否安装输入助手。
     有了输入助手，即使以管理员身份运行的窗口在前台，光标也能移到客户端。
   - Windows 客户端：UAC 询问一次是否安装输入助手。输入助手让服务端的鼠标和键盘也能
     操作锁屏、UAC 窗口和以管理员身份运行的窗口。拒绝也能正常使用，之后可以在设置窗口
     中安装。
   - macOS：在系统设置 > 隐私与安全性 > 辅助功能中允许 Floe；服务端还要允许输入监控。
     macOS 15 及以上版本询问是否允许查找本地网络上的设备时，请允许（隐私与安全性 >
     本地网络），否则 Floe 无法连接。
   - 开启了防火墙的 macOS 服务端：询问一次管理员密码，以放行 Floe。

   通过 Scoop 或 winget 安装的 Floe 没有**安装**按钮。从开始菜单或用 `floe` 命令打开时，它会
   同样询问是否安装输入助手；之前拒绝过则不再询问。如需每次登录时启动，请在**程序**标签页中
   打开**登录时启动**。

   在终端中，`floe install server` 或 `floe install client` 的作用相同（把 `floe` 换成
   下载的文件名）。

   要再次打开设置窗口，请点击托盘图标（GNOME 上：双击，或按中键；macOS 上：在菜单栏
   图标的菜单中选“Floe 设置”）。托盘菜单里的“关于 Floe”会显示版本、实时状态和速率，
   并提供更新。

   <details>
   <summary>详细说明</summary>

   **Windows 服务端：防火墙**

   - 规则“Floe server (TCP)”和“Floe server (UDP)”放行服务端端口（未改动时为 24900）
     上的 TCP 和 UDP，专用、域和公用网络都适用。
   - 服务端每次启动时都会检查：这些规则是否存在、是否启用、是否放行该端口、是否指向
     服务端正在运行的程序，以及是否有规则阻止该程序（取消 Windows 自己的“允许访问”
     窗口时，Windows 会创建这样的阻止规则）。不符合时（客户端改为服务端、更改了端口、
     规则被删除、更新后 Floe 移到了别的文件夹），UAC 会再次询问；批准后会重新创建规则，
     并删除阻止规则。
   - 拒绝后服务端在没有规则的情况下运行，并在下次启动时（下次登录或重新启动 Floe 时）
     再次询问。

   **Windows 客户端：输入助手**

   - 同一次授权会添加接收光标移动的防火墙规则“Floe input helper (UDP)”和“Floe (UDP)”。
     没有它们，Windows 会直接丢弃。关闭输入助手时，规则也会删除。
   - 输入助手运行时，服务端的鼠标和键盘输入全部由它完成，因此以管理员身份运行的窗口打开或
     关闭时输入不会中断。拖放的文件和剪贴板仍由您账户下的 Floe 处理。以管理员身份运行
     的窗口在前台时，拖动所用鼠标按钮的按下和松开由助手完成，因此文件可以放到其他窗口和
     桌面上，但不能放到该窗口上。两台电脑都需要 0.5.0，Floe 程序的文件名
     也要保持下载或安装时的原样。如果输入助手停止或没有响应，输入由 Floe 接管，
     助手刚才没来得及输入的按键和点击也由 Floe 补上。在以管理员身份运行的窗口中输入的内容
     不交给 Floe，而是等待下一个助手约 1 秒。
   - 登录之后，在您账户下的 Floe 启动之前，桌面上的输入也由输入助手完成，最长一分钟，
     因为 Windows 要过几秒才运行自启动程序。仅限设置了登录时启动 Floe 的账户。
   - 输入助手单独保存服务端地址、配对字符串和本客户端的名称。在设置窗口中更改其中任何一项，
     或在服务端与客户端之间切换时，UAC 会询问一次，然后把新的值交给它。如果拒绝，**程序**
     标签页会提示输入助手仍在使用更改前的设置，并提供重试按钮。
   - 输入助手有一把只有 Windows 和管理员能读取的密钥，并用它向服务端证明自己就是输入助手。
     服务端会记住每台 Windows 客户端第一次连接时的助手密钥。这个助手保持连接期间，在锁屏、UAC 窗口或以
     管理员身份运行的窗口中输入的内容只发给这个助手，不会发给以同一客户端名称连接的其他
     程序。服务端和客户端都需要 0.5.0。关闭输入助手时，服务端也会忘记这把密钥。重新安装
     Windows 后，助手的密钥会改变，服务端不再接受：**程序**标签页会给出提示，在服务端的
     设置窗口中点击该客户端旁边的**忘记**，即可接受新的助手。
   - 如果拒绝，设置窗口**程序**标签页的**也可操作锁屏和 UAC 窗口**下方会说明原因，并
     提供稍后安装的按钮。
   - 不需要它时，关闭该开关即可，也可以在设置文件中写入 `secure_desktop = off`。

   **Windows 服务端：输入助手**

   - 它的开关在设置窗口的**程序**标签页中：**以管理员身份运行的窗口在前台时也可操作**。
   - 服务端自己的 UAC 窗口、锁屏和登录界面照常由服务端的鼠标和键盘操作。
   - 更新 Floe 后，如果设置窗口提示输入助手版本不同，请同时更新它，否则这类窗口在前台时
     光标又会停在边界。

   **macOS**

   - Floe 会放到 `~/Applications/Floe.app`（用 Homebrew 安装时，留在 Homebrew 放置的
     位置），登录时通过启动代理启动。
   - 获得允许之前 Floe 会等待；允许后自动重新启动，菜单栏里出现 Floe 图标。
   - Floe.app 还会询问一次能否显示通知。允许后，正在接收的复制内容的通知上会有取消
     按钮。用 Homebrew 安装的 Floe 不是应用包，没有这个按钮。
   - 服务端的防火墙：Floe 会加入系统设置 > 网络 > 防火墙 > 选项中的允许列表。服务端
     每次启动时，若防火墙已开启，都会检查它是否放行 Floe。未放行时（客户端改为服务端、
     之后才开启防火墙、Floe 被移出列表或改为阻止（在 macOS 自己的“接受传入连接”窗口中
     拒绝就会这样）、更新后 Floe 移到了别的文件夹），会再次询问管理员密码。拒绝后服务端
     在未放行的情况下运行，并在下次启动时（下次登录或重新启动 Floe 时）再次询问。如果
     那里开启了**阻止所有传入连接**，Floe 不会询问，客户端也无法连接，请关闭它。
   - 卸载：`~/Applications/Floe.app/Contents/MacOS/floe uninstall`；用 Homebrew
     安装的，先运行 `floe uninstall`，再运行 `brew uninstall floe`。防火墙允许列表中的
     Floe 会保留，请在那里删除。

   **终端**

   - macOS 上为 `./Floe.app/Contents/MacOS/floe install client`。
   - 在 Windows PowerShell 5.1 中，由于 Floe 不是控制台程序，`> out.txt` 无法保存输出；
     请改用 `| Out-File out.txt`，或在 cmd 中运行。

   </details>

在 Linux 的 GNOME、KDE Plasma（Wayland）上，桌面会在服务端询问是否允许输入捕获，在
客户端询问是否允许远程交互，请允许。要把文件放到服务端上，还要允许服务端随后询问的
远程控制。X11 会话不会询问。

<details>
<summary>详细说明</summary>

- 在 GNOME 46 上，服务端每次启动都会被询问，而且不共享自己的剪贴板：GNOME 46 的输入
  捕获门户这两样都不提供。
- 如果在服务端运行时从桌面停止输入捕获，托盘会显示原因；至少 30 秒之后，有客户端
  重新连接时会再次询问。每拒绝一次，这个间隔就会变长，最长一小时。会记住权限的桌面
  可能不再询问。
- 在 KDE Plasma 上，请在该对话框中勾选“without asking next time”。GNOME 和 KDE
  Plasma 客户端只询问一次，并记住你的选择。
- 服务端的远程控制只询问一次。允许后，从客户端拖来的文件可以放到服务端上；GNOME 和
  KDE Plasma 服务端还会在把文件拖到客户端之后按下 Escape，让服务端上的拖动也结束。
  不允许的话，这样拖动后回到服务端的第一次点击不起作用，其他功能照常可用。如果服务端运行时桌面结束了远程控制，下次拖动文件时会重新打开；
  不记住权限的桌面会在那时再次询问。
- 这类服务端若用不了 FUSE（没装 fuse3，或像容器里那样没有 /dev/fuse），还没传完的
  文件（比如大文件夹）放不到 Dolphin 这类 KDE 程序里：KDE 程序最多只等一秒。GNOME
  程序会等到传完。
- 在 GNOME 客户端上，鼠标每秒报告超过 1000 次时，移动会减到每秒约 1000 次，每次都用
  最新的位置。正忙的程序收到更多移动时，GNOME 会把它当作无响应的程序并丢掉点击。

</details>

## 更新

请把服务端和所有客户端更新到同一版本，版本不同可能无法连接。哪一边落后，“关于 Floe”
窗口、设置窗口、托盘菜单和通知都会提示。

- 托盘菜单中的**关于 Floe** 和设置窗口的**更新**标签页会显示版本、检查并安装新版本，
  标签页中还会列出更新内容。只安装签名核对无误的发布。
- 运行中的 Floe 也会每 6 小时检查一次；如果最近一小时内没有检查过，启动后不久也会
  检查。有新版本时，弹出带**更新**按钮的通知，并在托盘菜单中加入**更新到 Floe X.Y.Z**。
  在**更新**标签页的**自动检查更新**里可以关闭，或更改间隔（每小时、每 6 小时、每 12 小时、
  每天、每周）。
- 打开下载的更新版本 Floe 时，会先询问。**更新**会替换已安装的 Floe（以及已开启的输入
  助手）并重新启动；**仅本次运行**则保留已安装的 Floe。
- 无论用哪种方式更新，新版本首次启动时都会弹出一次通知，说明已更新。
- 在 Windows 上，输入助手会随 Floe 通过同一次 UAC 一并更新。用 `scoop update` 或
  `winget upgrade` 更新后，新的 Floe 启动时会弹出 UAC 询问，每个版本一次。如果只有
  输入助手落后，会用通知询问是否更新。
- 用 `.deb` 或 `.rpm` 安装的 Floe 也会自行更新：下载新版本的安装包，询问管理员密码
  （pkexec）后用 `apt-get`、`dnf` 或 `zypper` 安装。如果没有 pkexec、取消了密码输入
  或安装失败，会给出手动安装已下载安装包的命令。
- 用 Homebrew、Scoop、winget 或 AUR 安装的 Floe 不会自行更新，通知中会给出命令（如
  `brew upgrade floe`、`scoop update floe`、`yay -Syu floe-kvm-bin`）。Scoop 不会更新正在运行的
  程序：请先在托盘菜单中退出 Floe，更新完成后 Scoop 会重新启动它。
- 在 macOS 上，旧版本安装在 `~/.local/bin/floe` 的 Floe，会在新版本首次启动时移到
  `~/Applications/Floe.app`。这时 macOS 可能会再次请求辅助功能（服务端还有输入监控）
  和通知权限。

## 设置

运行 `floe settings` 或不带参数运行 `floe` 会打开设置窗口，也可以从托盘菜单打开。
保存后立即生效。

设置分在几个标签页中。标签上的红点表示有需要查看的内容：有新版本，或者 Windows 上的
输入助手已关闭、版本不同，或仍在使用更改前的设置。

- **连接**：服务端或客户端、配对密钥和地址。服务端和客户端都在该端口上使用 TCP 和 UDP：请在服务端放行入站连接，
  在客户端放行出站连接。

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-connection.zh-CN-0.4.2-dark.gif" />
    <img src="docs/settings-connection.zh-CN-0.4.2.gif" alt="连接标签页：显示配对密钥，复制后再隐藏" width="480" />
  </picture>

- 服务端的**屏幕**：逐一显示服务端的每台显示器，把客户端拖到它们周围或另一台客户端
  旁边。连接过一次的客户端按实际显示器的形状绘制，每台显示器标出编号和分辨率，同一台
  电脑的显示器放在一块写有名称的浅色底板上；当前未连
  接的客户端按最后一次看到的显示器形状淡色绘制，并标出“未连接”。屏幕
  较多时，点布局角落的箭头按钮可以另开一个大窗口，在一个窗口里移动，另一个窗口也同步移
  动。右键点击客户端，可以把
  它的显示器分成两部分、服务端两侧各放一部分（左右或上下，取显示器能分开的方向；与布局
  下方的**分开**相同），也可以改名、改变靠哪一侧和靠哪台显示器，或删除它。位置被
  占、无法分开的方向显示为灰色，并注明被什么占着。右键点击本机的显示器或空白处，即可在
  那里添加客户端。
  在上方的方案列表里选一个，服务端立即改用它。**添加**用当前布局新建方案，**编辑名称**
  改名，**删除**删掉它（最后一个会保留）。最多 20 个。

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-screens.zh-CN-0.4.2-dark.gif" />
    <img src="docs/settings-screens.zh-CN-0.4.2.gif" alt="屏幕标签页：把本机右侧的 Ubuntu 屏幕拖到左侧，再添加名为 macos 的客户端" width="480" />
  </picture>

- 服务端的**光标切换**：光标到屏幕边缘时直接过去、只在按住按键（Ctrl、Alt、Shift 或自定
  义组合）时过去，还是仅用快捷键切换，以及切换到下一屏幕的快捷键。点击组合按钮后按下按
  键即可设置，按 Esc 取消。

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-switching.zh-CN-0.4.2-dark.gif" />
    <img src="docs/settings-switching.zh-CN-0.4.2.gif" alt="光标切换标签页：改为按住按键时才越过边缘并选择 Shift，再改为仅用快捷键，把快捷键设为 Ctrl+Alt+N" width="480" />
  </picture>

- **文件**（客户端上为**输入与文件**）：通知和一次接收的最大大小，客户端上还有滚轮方向。

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-files.zh-CN-0.4.2-dark.gif" />
    <img src="docs/settings-files.zh-CN-0.4.2.gif" alt="文件标签页：关闭通知再打开，把单次接收的上限设为 8G" width="480" />
  </picture>

- **程序**：语言、主题（浅色、深色或跟随系统）、安装、登录时启动，以及 Windows 的输入助手。

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-program.zh-CN-0.4.2-dark.gif" />
    <img src="docs/settings-program.zh-CN-0.4.2.gif" alt="程序标签页：打开语言列表，切换主题后再切回" width="480" />
  </picture>

- **更新**：版本、新版本的更新内容和安装按钮，以及检查间隔。

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-updates.zh-CN-0.4.2-dark.gif" />
    <img src="docs/settings-updates.zh-CN-0.4.2.gif" alt="更新标签页：检查新版本，关闭自动检查再打开，并打开检查间隔列表" width="480" />
  </picture>

### 设置文件

所有设置保存在一个文本文件里，每行一个 `键 = 值`（`#` 之后是注释）。位置在 Windows 上是
`%APPDATA%\floe\floe.conf`，其他系统上是 `~/.config/floe/floe.conf`（设置了
`XDG_CONFIG_HOME` 时为 `$XDG_CONFIG_HOME/floe/floe.conf`）。所有键都可以省略。未知的键、
重复的键和无效的值，会连同行号一起报告。

| 键 | 值 |
|---|---|
| `role` | `server` 或 `client` |
| `secret` | 配对字符串 |
| `listen` | 服务端接受连接的地址和端口，默认为 `0.0.0.0:24900` |
| `server` | 客户端要连接的服务端：`HOST` 或 `HOST:PORT` |
| `name` | 服务端摆放这台客户端屏幕时使用的名称，默认为主机名 |
| `side`、`align`、`offset`、`server_monitor` | 服务端上不论名称、放置客户端的位置，依次为：`left`、`right`、`top`、`bottom` 之一；`proportional`（默认）、`top`、`center`、`bottom` 之一；沿该边平移的像素数；服务端显示器的编号，第一台为 0（设置窗口中显示为显示器 1）。不要让两台 Windows 电脑共用这个位置：输入助手先连上的那台会一直占用，另一台会被拒绝，请按下一行分别写上名称 |
| `client.NAME.side`、`.of`、`.align`、`.offset`、`.server_monitor` | 服务端上名为 NAME 的客户端的位置：取值同上，`of` 为 `server`（默认）或另一台客户端的 NAME |
| `split`、`client.NAME.split` | 服务端上把服务端放在客户端的显示器之间：在不穿过任何显示器的分界线中，从左边（`top`、`bottom` 时从上边）数第 N 处（1 到 15）分成两部分，服务端两侧各放一部分。无法在该处分开时（只剩一台显示器）整个屏幕放在 `side` 一侧。`of` 为另一台客户端时不能使用 |
| `language` | `en`、`ko`、`ja`、`zh-CN`、`zh-TW`、`de`、`fr`、`es` 或 `system`（默认） |
| `theme` | `system`（默认）、`light` 或 `dark` |
| `notify` | `on`（默认）或 `off`：文件复制的通知 |
| `max_copy_size` | 从其他电脑接收的最大复制大小（如 `64G`），或 `off`（默认） |
| `secure_desktop` | `on`（默认）或 `off`：Windows 输入助手 |
| `update_check` | `on`（默认）或 `off`：自动检查新版本 |
| `update_check_every` | 检查间隔：`6h`（默认），或 `1h`、`1d`、`1w` 这样以小时、天、周为单位的值 |
| `swap_control_command` | macOS 客户端上为 `on` 或 `off`（默认）：服务端的 Ctrl 键作为 Command、Windows 键作为 Control，Ctrl+C 和 Ctrl+V 即可复制和粘贴 |
| `reverse_wheel` | 客户端上为 `on` 或 `off`（默认）：滚轮的上下和左右方向都反过来 |
| `cross` | 服务端上光标越过屏幕边缘的方式：`free`（默认）直接越过；`held` 仅在按住 `cross_keys` 时越过；`hotkey` 不从边缘越过，只用 `next_screen_hotkey` 切换。使用 `held` 时，回到服务端也不需要按键 |
| `cross_keys` | 服务端上 `cross = held` 时要按住的键：`ctrl`（默认）、`alt`、`shift`、`meta`（Windows 键或 Command 键），或 `ctrl+shift`、`ctrl+space` 这样的组合。为越过边缘而按住的键不会输入到客户端 |
| `next_screen_hotkey` | 服务端上把光标移到下一个已连接屏幕中央的快捷键，最后一个屏幕之后回到服务端：如 `ctrl+alt+n`，或 `off`（默认）。与 `cross` 的取值无关，都可使用 |

布局方案存放在同一文件夹的 `profiles.conf` 里。`profile` 是正在用的方案名称（不写时为
`default`），`profile.NAME.KEY` 是其他方案的布局键，如 `profile.Home.side`、
`profile.Home.client.laptop.side`。

运行 `floe server` 和 `floe client` 时，主要的键也可以用选项指定（见 `floe --help`）。
配对字符串请保存在只有自己能读取的文件里，用 `--secret-file 文件` 传入；文件写成 `-`
则从标准输入读取。不建议使用 `--secret`：写在它后面的内容会出现在进程列表里，同一台
电脑上的其他用户可能会看到。

## 已知限制

- 对整个系统的鼠标移动挂钩子的程序，会让两边的光标都变慢。在 Windows
  客户端上，按住按钮画的线可能跟不上或切掉拐角。关掉那个程序即可恢复。
- GNOME 50 及以前、KDE Plasma 6.7 之前的服务端没有剪贴板：无法共享自己的剪贴板，也无法
  粘贴客户端复制的内容，但这些内容仍会传到其他客户端。
- KDE 的 Klipper 会恢复被清空的剪贴板，所以在 KDE 上清空的内容仍会留着。GNOME 也会恢复
  Floe 清空的剪贴板。
- macOS 上 Chrome 无痕窗口中复制的内容没有标记，会被发送。
- wlroots 桌面上的服务端不能放下从客户端拖来的文件；Windows 服务端上，如果拖着文件过来时
  以管理员身份运行的窗口在前台，也不能放下。
- 服务端为 Wayland 时，`cross = held` 和 `next_screen_hotkey` 只能在桌面允许的范围内工作。
  GNOME 不告知哪些键被按住，因此不能使用 `held`，此时光标不会越过边缘。KDE Plasma 上只能用
  Ctrl、Alt、Shift、Meta。快捷键可在 GNOME 48 及以上和 KDE Plasma 上使用，桌面会询问一次是否
  允许；桌面自己占用的组合（如 GNOME 的 Ctrl+Alt+右方向键）不能使用。在 wlroots 桌面上，
  快捷键仅在光标位于客户端时有效。
- Linux 上直接共享正在使用的桌面（GNOME 远程桌面、KRdp、KRFB）时，无法识别为远程会话，
  共享期间输入仍会传递。

## 工作原理

<p align="center"><img src="assets/how-it-works.zh-CN.svg" alt="Floe 的工作方式：服务端捕获鼠标和键盘，通过 UDP 发送光标，同时通过 UDP 和 TCP 发送按键，通过 TCP 发送剪贴板和文件到客户端" width="860" /></p>

- **配对。** 客户端通过 TCP 连接服务端的 24900 端口。双方不发送配对密钥，就能证明持有
  同一个密钥（CPace），并生成仅用于本次连接的密钥。此后的通信全部加密：
  两台电脑的 CPU 都支持 AES 加速指令时，使用更快的 AES-256-GCM，否则使用
  ChaCha20-Poly1305。Floe 会自动选择，日志中会显示当前连接使用哪一种。
- **服务端身份。** 服务端用首次运行时生成、存放在设置文件旁的自有密钥（`server.key`）为
  连接签名。客户端只接受配对字符串所指的服务端，持有配对密钥的其他电脑无法冒充。只含
  配对密钥的配对字符串（在客户端或由较早的 Floe 生成）会接受第一个持有该密钥的服务端，
  之后只接受它（`known_servers`）。服务端密钥变了，客户端会停止连接并提示；请重新粘贴
  配对字符串。
- **光标。** 光标在客户端上时，服务端通过 UDP 把位置发到相同编号的端口，并从客户端所连接的
  服务端地址发出，所以客户端的防火墙会把它当作 keepalive 的应答放行。客户端只用最新位置。
  按住按钮时，同时到达的位置也会放入，最多 0.5 毫秒的量；每个数据包还会重复携带最近
  64 毫秒的位置（最多 64 个），即使丢包也能保住画出的线条形状。光标移动
  期间，客户端每毫秒唤醒一次，处理器不会进入深度休眠。
- **尺寸比例。** 移动距离按客户端屏幕与服务端屏幕的尺寸之比缩放，尺寸相同时 1 像素就是
  1 像素。
- **按键、剪贴板、文件。** 按键、按钮、滚轮和剪贴板走 TCP 连接，文件走旁边的第二条连接。
  按键、按钮和滚轮同时也通过 UDP 发送，并重复发送到客户端答复已收到为止，所以丢包时点击
  不必等 TCP 发现并重传。客户端按编号计数，先到的那份只放入一次，顺序与发送时一致。任何
  一方是较早的 Floe 时只走 TCP。
  光标在客户端上时，服务端以略低于测得链路速度的速率、分成小块发送文件，光标和按键几乎不必等待。在客户端
  复制的文件会边到达服务端边传给其他客户端。按钮会带上按下时的位置，即使比光标位置先到，
  也会在该处按下。
- **在终端粘贴（有 FUSE 的 Linux）。** 文件还在接收时就已放到剪贴板。
  `wl-paste -t text/uri-list`（Wayland）或
  `xclip -selection clipboard -o -t text/uri-list`（X11）会输出
  `file:///run/user/<uid>/floe/stream/paste/<id>/<名称>`，从该路径 `cp` 即可边收边复制。
  `cp` 读了 1 MiB 及以上后中止，3 秒后接收也会取消。这个文件夹读完后会消失，所以不留在
  Klipper 历史里。
- **Windows 输入助手。** 在服务端上，只在以管理员身份运行的窗口在前台、且光标位于客户端时
  读取鼠标和键盘。启用 `cross = held` 或 `next_screen_hotkey` 后，光标位于服务端、且这样的
  窗口在前台时，也会读取修饰键和这些组合中的键，不读取其他键；按住 `cross_keys` 时还会读取鼠标。
  除此之外，这样的窗口在前台时，只把光标到达显示器边缘的位置告诉服务端，以便光标立即从那里过去。
  读到的内容只交给控制台会话中同一程序、同一版本的窗口。即便如此，以此账户运行的程序仍可以启动 Floe 并注入自己的代码，从而读取在管理员窗口中输入的内容。
  在客户端上，只有上一个助手在按住按键或鼠标按钮时被强制结束，助手才会查看在该电脑上按下的
  输入，直到松开它们为止；它只判断是不是那些按键和按钮，不保存也不发送。
  为了在该助手停止或没有响应时不丢失输入，服务端会把助手尚未确认的按键和点击只保留在内存中。
  超过 1 秒的不会转交给您账户下的 Floe。转交之前会询问该 Floe 最前面是什么，如果其间有以管理员
  身份运行的窗口、UAC 提示或锁定屏幕到过最前面，就不转交。在那里输入的内容只交给下一个助手；
  如果约 1 秒内没有下一个助手，就不会输入到任何地方。如果那时它正在连接，会再多等一会儿。
  助手没有运行时，您输入的内容会发给您账户下的 Floe，因此在这类窗口中输入的内容也可能有一部分
  发给它。助手开始运行后，在那里输入的内容会发给助手。
  助手只把已输入的数量告诉该 Floe，不会告诉是哪些键。
  如果助手在输入鼠标按钮的中途停住，该 Floe 会查看这台电脑的鼠标输入，直到助手恢复或结束，
  以防止那个按钮迟到；它不保存也不发送。
  发布版 Floe 只用带有 Floe 发布签名的文件来安装或更新该助手。
- **服务端锁定。** Windows 上锁定时光标立即回来；Linux（会通知 logind 的 GNOME 和 KDE
  Plasma）和 macOS 上在服务端下一次移动鼠标或按键时回来。
- **窗口绘制。** Windows 上没有 OpenGL 2.0 时（远程桌面、没有显卡驱动的虚拟机），改用
  wgpu 和 Direct3D 12，没有驱动时用 WARP。窗口开着时在控制台和远程桌面之间切换，窗口会
  原样重新打开。Linux 上缺少库时，会改用 Wayland 和 X11 中的另一种。都不行时，会说明原因
  以及如何改用设置文件。
- **X11。** Floe 使用 X 服务器的 XInput 2 和 XTEST 扩展，所以不会询问权限。

## 构建

Floe 是一个 Rust 工作区（Rust 2024 edition）。

```sh
make                 # build for this system: target/release/floe
make test            # run the tests
make update          # update the dependencies, and the libxkbcommon Floe carries
make release         # build, sign and publish the release (see below)
```

在 Mac 上，先安装 Xcode 命令行工具（`xcode-select --install`）。

在 Linux 上，`make` 还会构建 Floe 自带的 libxkbcommon，供没有该库的系统使用。这需要
`python3`、`bison`，首次构建还需要网络；无法构建时，`make` 会说明原因，并构建不带该库的
Floe。`make update` 会在新版本能于 Linux 发布容器（Docker）中构建并运行后，将该库升级到
新版本；对于有新主版本的 crate，只列出而不升级。

Windows 程序使用 GNU 工具链构建，可以在 Windows 上原生构建，也可以从 Linux 交叉构建：

```sh
rustup target add x86_64-pc-windows-gnu    # and mingw-w64 for the linker
cargo build --release --target x86_64-pc-windows-gnu -p floe
```

当 `Cargo.toml` 中版本对应的标签 `vX.Y.Z` 位于 HEAD 且已推送后，`make release` 会发布该
版本。需要 Docker、`gh`，以及通过 `RELEASE_NOTES=<文件>` 提供的发布说明。Windows 程序在
Debian 12 容器中构建，Linux 程序在 Debian 11 容器中构建，macOS 程序取自 CI 为该标签构建的
结果。随后用 `RELEASE_SIGNING_KEY`（默认为 `~/floe/floe-jolla.key`）为 `SHA256SUMS`
（第一行为 `# floe vX.Y.Z`）签名，生成 `SHA256SUMS.sig`。

`make` 生成的构建在更新时不检查签名。安装 Windows 输入助手前的签名检查只有发布版 Floe 才会进行。把 `FLOE_LATEST` 设为与 GitHub latest release API
格式相同的 `file://` JSON（下载 URL 也是 `file://`），没有新发布也能测试更新。

## 许可证

Apache License 2.0。见 [LICENSE](LICENSE)。Linux 程序自带 libxkbcommon，其许可证见
[THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES)，也可以用 `floe licenses` 查看。

---

<p align="center">如果 Floe 对你有帮助，请在 GitHub 上给它点个 Star。这能帮助更多人发现 Floe。</p>
