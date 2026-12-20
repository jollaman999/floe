<p align="center">
  <img src="assets/floe-512.png" alt="Floe 图标：光标从一块浮冰跳到另一块浮冰" width="200" />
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
  <img src="docs/kvm.zh-CN.gif" alt="一套鼠标键盘从 Windows 电脑延伸到 Ubuntu 电脑：在设置窗口中摆放屏幕，越过错开的边缘，复制粘贴并拖动文字、图片和文件" width="900" />
</p>

**Floe 让多台电脑共用一套鼠标和键盘。** 插着鼠标和键盘的那台电脑运行服务端，其余
每台电脑各运行一个客户端。把光标直接移过服务端屏幕的边缘，它就会接着进入摆放在那一侧
的电脑的屏幕，键盘也随之跟过去；再移回来，它就回来了。在一台电脑上复制的文本、HTML、
图片和文件，可以粘贴到另一台电脑上，文件也可以直接拖过去。

它为每秒上报一千次甚至更多的鼠标而设计：服务端鼠标的每一次移动都会即时传出，电脑之间
没有任何环节会把移动攒起来、之后再成批发送。

服务端和客户端可以运行在：

- Windows 10、11。
- Wayland 下的 Linux：GNOME 46 及以上（Ubuntu 24.04 及以上）、KDE Plasma 6.1 及以上（剪贴板：客户端从 Plasma 6.6、服务端从 6.7 起）。
  GNOME 45 需要在权限对话框中取消勾选“记住此选择”。Ubuntu 22.04 这类更旧的
  GNOME 缺少 Floe 需要的门户，请登录 X11 会话（“Ubuntu on Xorg”）。
- wlroots 桌面（Sway、Hyprland 等）上的 Linux：直接使用桌面自身的 Wayland 协议，
  无需额外设置。已在 Sway 上试过，并在 Hyprland 上试过客户端。
- Linux X11 会话（Xfce、Cinnamon、MATE 等）：剪贴板可以传递文本、HTML、图片和
  复制的文件。只在虚拟 X 显示上试过。
- macOS：已在 CI 中构建并通过单元测试，还没有在真实的 Mac 上试过。

一个服务端可以同时接入多个客户端。Floe 使用自己的协议，不能与 Synergy、Deskflow、
Input Leap 一起使用。

## 名字的由来

floe 指的是漂在海面上的一块平坦的浮冰。每台电脑是一块浮冰，光标从一块跳到下一块，然后
像冰面一直延伸下去那样滑行，中间没有任何东西拖慢它：图标表现的就是这个。这个名字很短，
作为命令很好输入，也点明了 Floe 唯一在意的事：光标在多台机器之间自由、顺滑地移动。

## 有何不同

| | Deskflow（及基于它的 Synergy） | Lan Mouse | Floe |
|---|---|---|---|
| 光标移动 | TCP，有序：每次移动都发送新位置，一个包迟到，它后面的所有移动都要等 | UDP（DTLS）：每次移动都作为一个单独的包，发送相对上一位置的位移（step） | UDP：每次移动都发送新位置，所以迟到或丢失的包不会拖住别的包，下一个包直接取代它 |
| 繁忙的桌面 | 若已有更多输入到达，客户端会跳到最新位置；在网络上被拖延的移动仍要等迟到的包 | 每次移动都按顺序重放，不做合并；丢失的包的位移就丢了 | 客户端跟不上时，只把最新的位置交给桌面；没有什么会卡在丢失的包后面 |
| 按键、按钮 | TCP，与移动在同一连接上 | UDP，与移动走同一通道，不重传 | TCP，有序，在 UDP 移动旁边使用独立的连接，所以不会丢键，也不会重复 |
| 加密 | TLS，默认开启，会校验对方电脑的证书指纹 | DTLS，始终开启；接收端只接受你授权过的指纹，但发送端不校验接收端的证书 | 始终加密：只有持有相同配对密钥的电脑才能连接（采用 CPace，所以录下的连接无从用来猜出密钥），服务端还用自己独有的密钥证明身份，持有配对密钥的其他电脑无法冒充它；每次连接都生成新密钥，按键（TCP）和光标移动（UDP）都用 ChaCha20-Poly1305 加密 |
| 剪贴板 | 文本、HTML 和图片；Wayland 上仅文本和图片，且仅在桌面门户允许访问剪贴板时可用 | 无（在其 README 中仍是待办项） | 文本、HTML、图片，双向（GNOME 50 及以前的服务端无法共享自己的剪贴板：其输入捕获门户不提供剪贴板） |
| 文件 | Deskflow 没有（旧的 Synergy 文件传输消息仍有定义，但不起作用）；Synergy 4（抢先体验，付费档）增加了文件传输 | 无 | 在文件管理器之间复制粘贴，或拖过屏幕边缘；用 SHA-256 校验 |
| Wayland 上的 Linux | 通过 InputCapture 和 RemoteDesktop 门户支持 GNOME 46+、KDE Plasma 6.1+（剪贴板仅 GNOME 50、Plasma 6.7.1 起支持）；wlroots 桌面上没有服务端 | GNOME 45+、KDE Plasma 6.1+、Sway、Hyprland 及其他 wlroots 桌面 | GNOME 45+、KDE Plasma 6.1+，以及 Sway、Hyprland 等 wlroots 桌面，服务端和客户端 |
| X11 上的 Linux | 服务端和客户端 | 仅接收端 | 服务端和客户端 |
| 屏幕布局 | 屏幕环绕彼此 | 每个客户端位于左、右、上或下 | 在设置窗口中按实际摆放拖动（错开或尺寸不同也照样）；客户端之间也可以相邻 |
| 许可证 | GPL-2.0（Synergy：商业） | GPL-3.0 | Apache-2.0 |

Deskflow 和 Lan Mouse 的内容于 2026 年 12 月对照其源代码（Deskflow v1.27.0、Lan Mouse v0.11.0）核实；支持的桌面版本来自各自的 README 和维护者的帖子。Synergy 是 Deskflow 的商业构建；较老的分支 Input Leap（2026 年已归档）和 Barrier（不再维护）未列入。

### 光标延迟

<p align="center"><img src="docs/latency-windows.svg" alt="从 Windows 11 服务端到 Ubuntu 26.04 GNOME 客户端，Floe、Deskflow 和 Lan Mouse 的光标延迟：1000 Hz 和 125 Hz 鼠标，干净网络、1% 丢包加 2 ms 抖动" width="860" /></p>

我们在两台电脑之间做了测量：Windows 11 服务端和 Ubuntu 26.04 GNOME（Wayland）
客户端接在同一个 2.5 Gbit 有线局域网上，两边屏幕都是 3840x2160（Floe 按客户端屏幕
与服务端屏幕的尺寸之比缩放移动距离，尺寸相同时服务端的 1 像素在客户端上也是 1 像素），
各工具使用各自的官方构建。用 1000 Hz 鼠标、在干净的网络上，三者的中位数相差不到
0.2 毫秒，Floe 与 Lan Mouse（0.40 毫秒和 0.42 毫秒）的差距在两台电脑时钟对齐的
误差以内。用 125 Hz 鼠标时 Floe 的中位数最低（Floe 0.60 毫秒，Lan Mouse 0.70 毫秒，
Deskflow 1.76 毫秒）：光标在 Floe 客户端上移动时，客户端每
毫秒醒来一次，这样在两次移动之间的 8 毫秒里处理器不会进入深度休眠。在 1% 丢包加
2 ms 抖动下，两种鼠标的中位数和第 99 百分位数都是 Floe 最低。

## 主要功能

- 在屏幕边缘切换：把光标直接移过设定的那条边，就会进入相邻的电脑；再从那条边移回来，
  光标就回来了。光标在客户端上时，服务端的光标停在原处，鼠标和键盘的所有输入都发往
  客户端。
- 按实际摆放布局：在设置窗口中把每块屏幕拖到它在桌上的实际位置，略高、略低、
  尺寸不同、或者错开一半都可以。光标会从离开处对应的位置过去，所以从大显示器到
  小显示器、或在错开摆放的显示器之间移动，都像一张连贯的桌面。
- 多个客户端：和 Synergy 一样，可以同时连接多个客户端。每个客户端既可以放在服务端
  旁边，也可以放在另一个客户端旁边。按键、鼠标按钮和滚轮只发给光标所在的客户端；
  光标移到另一个客户端时，原客户端上按住的按键和按钮会被视为已松开。
- 键盘：按物理按键原样发送，因此每台电脑都使用自己的键盘布局输入。韩文的韩/英键
  和汉字键也会一并发送。
- 剪贴板：支持文本、HTML 和图片，双向互通，连接后立即生效。在某个客户端复制的内容，
  可以在服务端和其他所有客户端上粘贴。密码管理器标记为机密后复制的密码不会发送
  （KeePassXC、Bitwarden 桌面版以及 Chrome 和 Firefox 内置的密码管理器都会做标记）。
  在 Chrome、Firefox 的无痕（隐私）窗口中复制的内容，浏览器也会加上同样的标记，因此同样
  不会发送（macOS 上的 Chrome 除外）。在复制其他内容之前，即使不带标记再次复制同一段文本，
  也不会发送。一端复制后又清空的内容（例如密码管理器过一会儿
  自动清除的内容）也会从另一端的剪贴板中清除；如果那一端在此期间复制了别的内容，
  则保持不变。KDE 的 Klipper 会立即恢复被清空的剪贴板，因此在 KDE 上清空的内容
  仍会保留。GNOME 也会恢复 Floe 清空的剪贴板，因此在另一端清空的内容在 GNOME 上
  仍会保留（在 GNOME 上清空的内容会从另一端清除）。
- 文件和文件夹：在一台电脑的文件管理器中复制，到另一台的文件管理器中粘贴。复制的
  同时就开始传输，使用单独的连接，不会拖慢按键，大小只受接收方磁盘剩余空间限制，接收后用 SHA-256
  校验。
  在有 FUSE 的 Linux 上，文件还在接收时就已放到剪贴板，所以也能在终端里取：
  `wl-paste -t text/uri-list`（Wayland）或
  `xclip -selection clipboard -o -t text/uri-list`（X11）会输出
  `file:///run/user/<uid>/floe/stream/paste/<id>/<名称>`，从该路径 `cp` 即可边收边
  复制。`cp` 读了 1 MiB 及以上后中止，3 秒后接收也会取消。文件全部读完且剪贴板
  换成别的内容后，这个文件夹就会消失。
- 一键回到服务端：在服务端按 Scroll Lock，光标立即回到服务端。Mac 会把 PC 键盘的
  Scroll Lock 识别为 F14，所以在 Mac 上按 F14。
- 连接断开时：客户端上按住的所有按键和按钮都会松开，服务端收回鼠标，客户端持续尝试
  重新连接。服务端不再响应时，客户端也会在几秒内发现。
- 权限只需授予一次：在 GNOME 和 KDE Plasma 上，客户端只会请求一次控制桌面的权限，
  并记住你的选择。
- 设置窗口和托盘图标：支持八种语言，更改立即生效，无需重启。可通过托盘菜单中的
  “关于 Floe”获取更新。

## 快速开始

1. 从[最新发布](https://github.com/jollaman999/floe/releases/latest)为每台电脑下载对应的
   程序：

   | 系统 | 文件 |
   |---|---|
   | Windows 10 和 11（x86_64） | `floe-windows-x86_64.exe` |
   | Linux x86_64（glibc 2.31 或更高版本） | `floe-linux-x86_64` |
   | Apple 芯片的 macOS | `floe-macos-aarch64.app.zip`（Floe.app） |
   | Intel 的 macOS | `floe-macos-x86_64.app.zip`（Floe.app） |
   | Ubuntu、Debian（x86_64） | `floe_X.Y.Z_amd64.deb` |
   | RHEL 9+、Rocky Linux 9+、Fedora、openSUSE（x86_64） | `floe-X.Y.Z-1.x86_64.rpm` |

   发布页中的 `SHA256SUMS` 列出了这些文件的校验和。每台电脑上请使用相同版本的 Floe：
   版本不同可能无法连接。

   也可以用包管理器安装，安装后直接运行 `floe` 命令：

   | 系统 | 命令 |
   |---|---|
   | macOS、Linux x86_64（[Homebrew](https://brew.sh)） | `brew install jollaman999/floe/floe` |
   | Windows（[Scoop](https://scoop.sh)） | `scoop bucket add floe https://github.com/jollaman999/scoop-floe`，然后 `scoop install floe` |
   | Ubuntu、Debian（上面的 `.deb`） | `sudo apt install ./floe_X.Y.Z_amd64.deb` |
   | RHEL 9+、Rocky Linux 9+、Fedora（上面的 `.rpm`） | `sudo dnf install ./floe-X.Y.Z-1.x86_64.rpm` |
   | openSUSE（上面的 `.rpm`） | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.x86_64.rpm` |

   用这种方式安装时，请把下文中的文件名换成 `floe`。用 `.deb` 或 `.rpm` 安装的，
   更新时从新的发布下载对应的安装包，再用同样的方式安装即可。

2. 运行下载的程序：

   - Windows：双击 `.exe` 文件。
   - Linux：先加上可执行权限，再运行：

     ```sh
     chmod +x floe-linux-x86_64
     ./floe-linux-x86_64
     ```

     在文件管理器中双击可能不会运行程序。
   - macOS：解压出 Floe.app，去掉浏览器给下载文件加的隔离属性，再在终端中运行。带着隔离属性时，
     macOS 不会启动未经 Apple 公证的程序。

     ```sh
     ditto -x -k floe-macos-aarch64.app.zip .
     xattr -dr com.apple.quarantine Floe.app
     ./Floe.app/Contents/MacOS/floe
     ```

     Intel 的 Mac 上文件名为 `floe-macos-x86_64.app.zip`。如果 Safari 已经解压，从 `xattr`
     这一行开始。用 `curl` 下载的文件没有隔离属性，此时 `xattr` 会提示 `No such xattr`，可以忽略。
     单个程序文件（`floe-macos-aarch64`、`floe-macos-x86_64`）也仍在发布中：用 `chmod +x`
     加上可执行权限，用 `xattr -d com.apple.quarantine` 去掉隔离属性，再同样运行。安装后它会
     放进 Floe.app：如果它就是该版本发布中的程序（校验和在 `SHA256SUMS` 中），会按与更新相同的
     检查下载同一版本发布中的 Floe.app 来用；否则（例如从源码构建的），会在它外面做出 Floe.app，
     macOS 不把这样做出的 Floe.app 视为已封印。

3. 设置窗口会打开：

   - 在**这台电脑**中，插着鼠标的那台选**服务器**，其他电脑选**客户端**。
   - **配对**：在服务端点**新建**和**复制**，然后粘贴到每台客户端上。在服务端生成的配对
     字符串还带有服务端密钥的指纹。
   - 在服务端的**屏幕布局**中：把每个客户端的方框拖到光标离开时所经过的屏幕边缘旁边。
   - 在客户端的**连接**中：填写服务端的地址，以及服务端用来摆放其屏幕的名称（留空时
     使用主机名）。

   更改会自动保存并立即生效。运行所需的值（配对密钥，服务端还要客户端的位置，客户端
   还要服务端地址）填好后，Floe 会立即带着托盘图标启动。之后再次运行下载的文件，也会
   这样启动，并同时打开设置窗口。

4. 在**安装**中点**安装**按钮。Floe 会被复制到固定位置，立即随托盘图标启动，此后每次登录
   时也会启动（可以用**登录时启动**打开或关闭）。在 Windows 服务端上，安装时会通过 UAC
   请求一次授权，让 Floe 通过防火墙：放行服务端端口（设置中没有改动时为 24900）上的 TCP
   和 UDP，专用、域和公用网络都适用。更改端口后，请点击**重新安装**。
   在 macOS 上，Floe 会被放到 `~/Applications/Floe.app`，登录时通过启动代理
   （`~/Library/LaunchAgents/io.github.jollaman999.floe.plist`）启动。它不再在终端里运行，
   所以当 macOS 询问时，请在系统设置 > 隐私与安全性 > 辅助功能中允许 Floe 本身，服务端还要
   允许输入监控。Floe.app 还会询问一次能否显示通知：允许后，正在接收的复制的通知上会有取消按钮。
   macOS 上暂时没有托盘图标：用 `~/Applications/Floe.app/Contents/MacOS/floe settings` 打开
   设置窗口，用 `~/Applications/Floe.app/Contents/MacOS/floe uninstall` 卸载。
   Floe 0.1.x 把程序放在 `~/.local/bin/floe`：新版 Floe 在安装时或更新后第一次启动时会把这个
   安装移到 Floe.app，这时 macOS 可能会再次请求辅助功能和通知权限（辅助功能列表中旧的 `floe`
   条目可以删除）。

   获得允许之前，Floe 不会退出，而是等待：通知会说明在哪里允许，允许后会自动重新启动。
   0.1.3 之后的版本中，macOS 程序使用 Floe 自己的证书签名。从 Floe.app（0.2.0 及以后）更新时
   会整体替换为同样签名的 Floe.app，权限依然保留；从 0.1.x 的单个程序安装移到 Floe.app 时，
   如上所述可能会再询问一次。0.1.3 及更早的版本没有签名，从这些版本第一次更新时，macOS 不再
   认可原来的条目：请在辅助功能列表中删除 `floe`（− 按钮），然后重新允许。

   在终端中，`floe install server` 或 `floe install client` 的作用相同（把 `floe` 换成
   下载的文件名；macOS 上为 `./Floe.app/Contents/MacOS/floe install client`）。

   之后要再次打开设置窗口，请点击托盘图标（GNOME 上：双击，或按中键）。

桌面会在服务端询问是否允许输入捕获，在客户端询问是否允许远程交互；请允许。在 GNOME 46 上，
服务端每次启动都会被询问，并且不共享自己的剪贴板，因为它的输入捕获门户这两样都不提供；
在 KDE Plasma 上，请在该对话框中勾选“without asking next time”。KDE Plasma
服务端还会询问一次是否允许远程控制：把文件拖到客户端之后，它会按下 Escape，
让服务端上的拖动也随之结束。在 X11 会话中不会询问任何东西：Floe 使用 X 服务器
的 XInput 2 和 XTEST 扩展。托盘菜单里的“关于 Floe”会显示版本、实时状态和速率，并提供
更新。

## 设置

`floe settings` 或不带参数运行 `floe` 会打开设置窗口：配对密钥、地址，以及用 Synergy
的方式通过拖动摆放在服务端显示器周围的客户端屏幕。可以从托盘菜单打开；保存的内容会
立即作用于正在运行的服务端或客户端。服务端和客户端都在该端口上同时使用 TCP 和 UDP：在服务端放行入站，在客户端放行
出站。

## 工作原理

<p align="center"><img src="assets/how-it-works.zh-CN.svg" alt="Floe 的工作方式：服务端捕获鼠标和键盘，通过 UDP 发送光标，通过 TCP 发送按键、剪贴板和文件到客户端" width="860" /></p>

客户端通过 TCP 连接服务端的 24900 端口。双方在不发送配对密钥的前提下互相证明自己持有
同一个配对密钥，并派生出仅用于本次连接的密钥。接着服务端用自己独有的密钥（首次运行时
生成，存放在设置文件旁的 `server.key`）为这次连接签名，客户端只接受配对字符串所写密钥
对应的服务端，因此持有配对密钥的其他电脑（比如另一台客户端）无法代替服务端应答。只含
密钥的配对字符串（在客户端上生成，或由较早的 Floe 生成）会接受第一个持有该密钥的服务端，
之后只接受它（记在设置文件旁的 `known_servers` 中）。如果服务端密钥变了，例如连同设置
一起删除后重新安装，客户端就不再连接，并提示服务端的身份已更改：在服务端的设置窗口复制
配对字符串，重新粘贴到每台客户端即可。光标在客户端上时，服务端把它的位置通过
UDP 发到相同编号的端口；客户端只保留收到的最新一个，并通过系统自带的输入 API 把光标放到
那里。按键、按钮、滚轮和剪贴板走 TCP 连接，复制的文件走旁边的第二条连接。

## 构建

Floe 是一个 Rust 工作区（Rust 2024 edition）。

```sh
make                 # build for this system: target/release/floe
make test            # run the tests
make update          # update the dependencies
make release         # build, sign and publish the release (see below)
```

`make release` 在 `Cargo.toml` 中版本的标签 `vX.Y.Z` 位于 HEAD 并已推送后发布该版本。
Windows 程序在 Debian 12 容器中构建，Linux 程序在 Debian 11 容器中构建，因此 Linux 程序可在 glibc 2.31 及更高版本上运行；
macOS 程序取自 CI 为该标签构建的结果。随后用发布密钥（`RELEASE_SIGNING_KEY`，默认为
`~/floe/floe-jolla.key`）为 `SHA256SUMS`（第一行为 `# floe vX.Y.Z`）签名，生成
`SHA256SUMS.sig`。需要 Docker、`gh`，以及通过 `RELEASE_NOTES=<文件>` 提供的发布说明。
信息窗口中的更新只安装签名和版本行都核对无误的发布；`make` 生成开发版构建，其更新不检查签名。

在 Mac 上，安装好 Xcode 命令行工具（`xcode-select --install`）后，同样的命令即可使用。

Windows 程序使用 GNU 工具链构建，可以在 Windows 上原生构建，也可以从 Linux 交叉构建：

```sh
rustup target add x86_64-pc-windows-gnu    # and mingw-w64 for the linker
cargo build --release --target x86_64-pc-windows-gnu -p floe
```

## 许可证

Apache License 2.0。见 [LICENSE](LICENSE)。
