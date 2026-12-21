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
  <img src="docs/kvm.zh-CN-0.2.0.gif" alt="一套鼠标键盘从 Windows 电脑延伸到 Ubuntu（GNOME）电脑和接在它旁边的 Kubuntu（KDE Plasma）电脑：在设置窗口中添加 Kubuntu 并拖到 Ubuntu 旁边，切换布局方案后再切回，光标从 Windows 经过 Ubuntu 进入 Kubuntu；文字粘贴到 Ubuntu，图片粘贴到 Kubuntu，文件从 Windows 拖过 Ubuntu 放到 Kubuntu 上" width="900" />
</p>

**Floe 让多台电脑共用一套鼠标和键盘。** 插着鼠标和键盘的电脑运行服务端，其余
电脑各运行一个客户端。把光标移出服务端屏幕的边缘，它就会进入摆在那一侧的电脑的
屏幕，键盘输入也随之过去；移回来，光标就回来了。在一台电脑上复制的文本、HTML、
图片和文件可以粘贴到另一台电脑上，文件还可以直接拖过去。

Floe 为每秒上报一千次及以上的鼠标而设计。服务端鼠标每移动一次就立即发出，电脑之间
没有任何环节会先攒下移动、再成批发送。

服务端和客户端支持以下环境：

- Windows 10、11。
- Wayland 下的 Linux：GNOME 46 及以上（Ubuntu 24.04 及以上）、KDE Plasma 6.1 及以上。
  剪贴板要求客户端为 Plasma 6.6 及以上、服务端为 6.7 及以上。GNOME 45 需要在权限
  对话框中取消勾选“记住此选择”。Ubuntu 22.04 等更旧的 GNOME 缺少 Floe 所需的桌面
  门户，请改为登录 X11 会话（“Ubuntu on Xorg”）。
- wlroots 桌面（Sway、Hyprland 等）上的 Linux：直接使用桌面自身的 Wayland 协议，
  无需额外设置。已在 Sway 上测试，并在 Hyprland 上测试了客户端。
- Linux X11 会话（Xfce、Cinnamon、MATE 等）：通过剪贴板传递文本、HTML、图片和
  复制的文件。已在虚拟 X 显示上测试。
- macOS：已在 CI 中构建并通过单元测试，尚未在真实的 Mac 上测试。

一个服务端可以同时连接多个客户端。Floe 使用自己的协议，不能与 Synergy、Deskflow、
Input Leap 混用。

## 名字的由来

floe 指漂在海面上的平坦浮冰。每台电脑是一块浮冰，光标从一块跳到下一块，像冰面
一直延伸那样滑过去，中间没有任何东西拖慢它。图标画的就是这个场景。这个名字很短，
作为命令很好输入，也点明了 Floe 唯一在意的事：让光标在多台电脑之间自由、顺滑地
移动。

## 有何不同

| | Deskflow（及基于它的 Synergy） | Lan Mouse | Floe |
|---|---|---|---|
| 光标移动 | TCP，有序：每次移动都发送新位置；一个包迟到，后面的所有移动都要等 | UDP（DTLS）：每次移动单独作为一个包，发送相对上一位置的位移（step） | UDP：每次移动都发送新位置，迟到或丢失的包不会拖住后面的包，下一个包直接取代它 |
| 繁忙的桌面 | 若已有更多输入到达，客户端直接跳到最新位置；在网络上被拖延的移动仍要等迟到的包 | 按顺序重放每次移动，不做合并；丢包的位移就此丢失 | 客户端跟不上时，只把最新位置交给桌面（按住按钮时，同时到达的位置也会交给桌面，以不让最新位置晚于 0.5 毫秒为限，保住画出的线条形状）；不会有东西卡在丢失的包后面 |
| 按键、按钮 | TCP，与移动共用同一连接 | UDP，与移动共用同一通道，不重传 | TCP，有序，与 UDP 移动分开使用独立连接，因此不会丢键，也不会重复 |
| 加密 | TLS，默认开启，校验对方电脑的证书指纹 | DTLS，始终开启；接收端只接受你授权过的指纹，但发送端不校验接收端的证书 | 始终加密：只有持有相同配对密钥的电脑才能连接（采用 CPace，录下的连接也无法用来猜出密钥）；服务端用自己独有的密钥证明身份，持有配对密钥的其他电脑无法冒充它；每次连接生成新密钥，按键（TCP）和光标移动（UDP）都用 ChaCha20-Poly1305 加密 |
| 剪贴板 | 文本、HTML 和图片；Wayland 上仅文本和图片，且仅在桌面门户允许访问剪贴板时可用 | 无（在其 README 中仍是待办项） | 文本、HTML、图片，双向（GNOME 50 及以前、KDE Plasma 6.7 之前的服务端没有剪贴板，因为其输入捕获门户不提供：既无法共享自己的剪贴板，也无法在服务端粘贴客户端复制的内容，但这些内容仍会传到其他客户端） |
| 复制的密码 | 不处理（不读取密码管理器和浏览器隐私窗口给复制内容加的标记） | 无（本身没有剪贴板共享） | 密码管理器标记为机密的复制内容，以及在 Chrome、Firefox 无痕窗口中复制的内容，都不发送（macOS 上的 Chrome 除外）；复制的一端清空剪贴板后，另一端也随之清空（KDE 和 GNOME 可能会恢复，见主要功能） |
| 文件 | Deskflow 没有（旧的 Synergy 文件传输消息仍有定义，但不起作用）；Synergy 4（抢先体验，付费档）增加了文件传输 | 无 | 在文件管理器之间复制粘贴，或拖过屏幕边缘；用 SHA-256 校验（wlroots 桌面上的服务端不能放下从客户端拖来的文件） |
| Wayland 上的 Linux | 通过 InputCapture 和 RemoteDesktop 门户支持 GNOME 46+、KDE Plasma 6.1+（剪贴板仅 GNOME 50、Plasma 6.7.1 起支持）；wlroots 桌面上没有服务端 | GNOME 45+、KDE Plasma 6.1+、Sway、Hyprland 及其他 wlroots 桌面 | GNOME 45+、KDE Plasma 6.1+，以及 Sway、Hyprland 等 wlroots 桌面，服务端和客户端 |
| X11 上的 Linux | 服务端和客户端 | 仅接收端 | 服务端和客户端 |
| 屏幕布局 | 屏幕彼此环绕 | 每个客户端位于左、右、上或下 | 在设置窗口中按实际摆放拖动（错开或尺寸不同也照样）；客户端之间也可以相邻 |
| 许可证 | GPL-2.0（Synergy：商业） | GPL-3.0 | Apache-2.0 |

Deskflow 和 Lan Mouse 一栏于 2026 年 12 月对照其源代码（Deskflow v1.27.0、Lan Mouse v0.11.0）核实；支持的桌面版本来自各自的 README 和维护者的帖子。Synergy 是 Deskflow 的商业构建。较老的分支 Input Leap（2026 年已归档）和 Barrier（不再维护）未列入。

### 光标延迟

<p align="center"><img src="docs/latency-windows.svg" alt="从 Windows 11 服务端到 Ubuntu 26.04 GNOME 客户端，Floe、Deskflow 和 Lan Mouse 的光标延迟：1000 Hz 和 125 Hz 鼠标，干净网络、1% 丢包加 2 ms 抖动" width="860" /></p>

测量在两台电脑之间进行：Windows 11 服务端和 Ubuntu 26.04 GNOME（Wayland）客户端
接在同一个 2.5 Gbit 有线局域网上，各工具使用各自的构建。两边屏幕都是 3840x2160。
Floe 按客户端屏幕与服务端屏幕的尺寸之比缩放移动距离，因此尺寸相同时，服务端的
1 像素在客户端上也是 1 像素。使用 1000 Hz 鼠标、在干净的网络上，三者的中位数相差
不到 0.3 毫秒；Floe 与 Lan Mouse（0.35 毫秒和 0.42 毫秒）的差距与两台电脑时钟对齐的
误差大小相当。使用 125 Hz 鼠标时，Floe 的中位数最低（Floe 0.61 毫秒，Lan Mouse 0.72
毫秒，Deskflow 1.81 毫秒）。光标在 Floe 客户端上移动时，客户端每毫秒唤醒一次，
所以在两次移动之间的 8 毫秒里，处理器不会进入深度休眠。在干净的网络上，两种鼠标的
第 99 百分位数也是 Floe 最低（1000 Hz 为 1.20 毫秒，125 Hz 为 1.42 毫秒）。在 1% 丢包
加 2 ms 抖动下，两种鼠标的中位数和第 99 百分位数都是 Floe 最低。

像 Volumouse 这样对整个系统的鼠标移动挂钩子的程序，会让两边的光标都变慢：无论是服务器读取的移动，
还是客户端注入的移动，Windows 都会先交给那个钩子。在运行这类程序的 Windows 客户端上，按住按钮
画的线可能跟不上或切掉拐角，关掉那个程序就能恢复原来的速度。

## 主要功能

- 在屏幕边缘切换：把光标移过设定的那条边，就会进入相邻的电脑；从那条边移回来，
  光标就回来了。光标在客户端上时，服务端的光标停在原处，鼠标和键盘的所有输入都
  发往客户端。光标移到其他屏幕期间，Windows 客户端会隐藏自己的光标。
- 按实际摆放布局：在设置窗口中，把每块屏幕拖到它在桌上的实际位置。略高、略低、
  尺寸不同或错开一半都可以。光标会从与离开处对齐的位置过去，所以从大显示器移到
  小显示器，或在错开摆放的显示器之间移动，都像在同一张桌面上。
- 多个客户端：和 Synergy 一样，可以同时使用多个客户端。客户端既可以放在服务端
  旁边，也可以放在另一个客户端旁边。按键、鼠标按钮和滚轮只发给光标所在的客户端。
  光标移到另一个客户端时，原客户端上按住的按键和按钮会被视为已松开。
- 键盘：按物理按键原样发送，因此每台电脑都用自己的键盘布局输入。韩文的韩/英键
  和汉字键也会发送。
- 剪贴板：文本、HTML 和图片双向互通，连接后立即可用。新连接的客户端会收到服务端
  或其他客户端最后复制的内容（只要服务端剪贴板里还有），可以马上粘贴（复制的文件
  和标记为机密的密码除外）；它自己的剪贴板在那里重新复制之前不会发给服务端。
  在某个客户端复制的内容，
  可以在服务端和其他所有客户端上粘贴。密码管理器标记为机密后复制的密码不会发送。
  KeePassXC、Bitwarden 桌面版以及 Chrome 和 Firefox 内置的密码管理器都会加这个
  标记。Chrome 和 Firefox 也会给无痕（隐私）窗口中复制的内容加上同样的标记，
  因此这些内容同样不会发送（macOS 上的 Chrome 除外）。在复制其他内容之前，即使
  不带标记再次复制同一段文本，也不会发送。一端复制后又清空的内容（例如密码管理器
  过一会儿自动清除）也会从另一端的剪贴板中清除；如果另一端在此期间复制了别的内容，
  则保持不变。KDE 的 Klipper 会立即恢复被清空的剪贴板，所以在 KDE 上清空的内容
  仍会留着。GNOME 也会恢复 Floe 清空的剪贴板，所以在另一端清空的内容在 GNOME 上
  仍会留着（在 GNOME 上清空，另一端也会清除）。
- 文件和文件夹：在一台电脑的文件管理器中复制，到另一台的文件管理器中粘贴。复制的
  同时就开始传输。传输走单独的连接，不会拖慢按键；大小只受接收方磁盘剩余空间限制；
  接收后用 SHA-256 校验。光标在客户端上时，服务端以测得的链路速度的四分之三发送
  文件，让光标和按键不必排在文件后面；接收方一时变慢，发送也会跟着慢下来，
  随后再恢复原来的速度。光标在服务端上时按全速发送。
  在某台客户端上复制的文件，会边到达服务端边传给其他客户端，因此其他客户端在
  接收过程中也能粘贴。
  在有 FUSE 的 Linux 上，文件还在接收时就已放到剪贴板，所以也能在终端里取：
  `wl-paste -t text/uri-list`（Wayland）或
  `xclip -selection clipboard -o -t text/uri-list`（X11）会输出
  `file:///run/user/<uid>/floe/stream/paste/<id>/<名称>`，从该路径 `cp` 即可边收边
  复制。`cp` 读了 1 MiB 及以上后中止，3 秒后接收也会取消。文件全部读完且剪贴板
  换成别的内容后，这个文件夹就会消失，所以 Floe 不让 KDE 的剪贴板历史（Klipper）
  保留这个路径。
- 拖放文件：在文件管理器中拖动文件越过屏幕边缘，放到另一块屏幕上。服务端到客户端、
  客户端到服务端、客户端到另一台客户端都可以。拖动会跟着光标走：穿过服务端的屏幕
  到达另一侧的客户端，或从客户端继续到服务端或下一台客户端。
- 一键回到服务端：在服务端按 Scroll Lock，光标立即回到服务端。Mac 会把 PC 键盘的
  Scroll Lock 识别为 F14，所以在 Mac 上按 F14。
- 服务端锁定时：服务端锁定期间，或屏幕被另一个用户的会话占用期间，光标回到服务端且
  不会移到客户端，所以在锁定的服务端前无法操作客户端。Windows 上锁定时立即回来；
  Linux（会通知 logind 的 GNOME 和 KDE Plasma）和 macOS 上在服务端下一次移动鼠标或
  按键时回来。客户端自己的锁屏照常由服务端的鼠标和键盘操作。
- 远程连接时暂停：这台电脑通过远程会话使用期间，Floe 不与其他电脑传递鼠标和键盘，
  并用通知提示一次；远程会话结束后自动恢复。能识别的有：Windows 远程桌面；Linux 上的
  xrdp、通过 SSH 转发的 X 显示等远程登录；macOS 的屏幕共享和远程管理。Linux 上直接
  共享正在使用的桌面（GNOME 远程桌面、KRdp、KRFB）时无法识别，所以共享期间输入仍会
  传递。
- 连接断开时：客户端上按住的所有按键和按钮都会松开，服务端收回鼠标，客户端不断
  尝试重新连接。服务端不再响应时，客户端也会在几秒内发现。
- 权限只需授予一次：在 GNOME 和 KDE Plasma 上，客户端只请求一次控制桌面的权限，
  并记住你的选择。
- 设置窗口和托盘图标：支持八种语言，有浅色和深色两种外观，更改无需重启即可生效。
  新版本也在这里提示和安装（见下文“更新”）。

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

   `.deb` 和 `.rpm` 还会一并安装设置窗口和信息窗口所需的 X11、Wayland 库。
   在最小化安装的桌面上使用 `floe-linux-x86_64` 时，如果窗口打不开，请自行安装，
   例如在 Ubuntu 上运行 `sudo apt install libxkbcommon-x11-0`。

   发布页中的 `SHA256SUMS` 列出了这些文件的校验和。请在每台电脑上使用相同版本的
   Floe，版本不同可能无法连接。

   也可以用包管理器安装，安装后直接运行 `floe` 命令：

   | 系统 | 命令 |
   |---|---|
   | macOS、Linux x86_64（[Homebrew](https://brew.sh)） | `brew install jollaman999/floe/floe` |
   | Windows（[Scoop](https://scoop.sh)） | `scoop bucket add floe https://github.com/jollaman999/scoop-floe`，然后 `scoop install floe` |
   | Ubuntu、Debian（上面的 `.deb`） | `sudo apt install ./floe_X.Y.Z_amd64.deb` |
   | RHEL 9+、Rocky Linux 9+、Fedora（上面的 `.rpm`） | `sudo dnf install ./floe-X.Y.Z-1.x86_64.rpm` |
   | openSUSE（上面的 `.rpm`） | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.x86_64.rpm` |

   用这种方式安装时，请把下文中的文件名换成 `floe`。

2. 运行下载的程序：

   - Windows：双击 `.exe` 文件。
   - Linux：先加上可执行权限，再运行：

     ```sh
     chmod +x floe-linux-x86_64
     ./floe-linux-x86_64
     ```

     在文件管理器中双击可能无法运行。
   - macOS：最简单的方法是用 [Homebrew](https://brew.sh)：

     ```sh
     brew install jollaman999/floe/floe
     floe
     ```

     不用 Homebrew 的话，下载 Floe.app 并解压，去掉浏览器加上的隔离属性，然后在终端中
     运行：

     ```sh
     ditto -x -k floe-macos-aarch64.app.zip .
     xattr -dr com.apple.quarantine Floe.app
     ./Floe.app/Contents/MacOS/floe
     ```

     Floe 用自己的证书签名，但没有经过 Apple 公证（公证需要 Apple Developer ID），
     所以带着隔离属性时，无论是否双击，macOS 都不会启动它。Homebrew 不会给 formula
     下载的文件加隔离属性。Intel Mac 上的文件是 `floe-macos-x86_64.app.zip`。如果
     Safari 已经解压好了，从 `xattr` 那一行开始。用 `curl` 下载的文件没有隔离属性，
     `xattr` 会提示 `No such xattr`，可以忽略。

3. 设置窗口会打开：

   - 在**这台电脑**中，插着鼠标的那台选**服务器**，其他电脑选**客户端**。
   - **配对**：在服务端点**新建**和**复制**，然后粘贴到每台客户端上。在服务端生成的
     配对字符串还带有服务端密钥的指纹。
   - 在服务端的**屏幕布局**中：把每个客户端的方框拖到光标离开时经过的屏幕边缘旁边。
   - 在客户端的**连接**中：填写服务端的地址，以及服务端摆放这块屏幕时使用的名称
     （留空时使用主机名）。

   更改会自动保存并立即生效。运行所需的值（配对密钥，服务端还需要客户端的位置，
   客户端还需要服务端地址）填好后，Floe 会立即带着托盘图标启动。之后再次运行下载的
   文件，也会这样启动，并同时打开设置窗口。

4. 在**安装**中点击**安装**按钮。Floe 会被复制到固定位置，随托盘图标立即启动，此后
   每次登录时也会启动（可以用**登录时启动**打开或关闭）。在 Windows 服务端上，安装时
   会通过 UAC 请求一次授权，让 Floe 通过防火墙：放行服务端端口（设置中未改动时为
   24900）上的 TCP 和 UDP，专用、域和公用网络都适用（规则“Floe server (TCP)”和
   “Floe server (UDP)”）。以客户端身份安装后改为服务端，或更改了端口时，服务端会在
   启动时以同样的方式询问。拒绝后不会在每次登录时再问；要再问一次，请点击**重新安装**。
   在 Windows 客户端上，首次安装时还会通过 UAC 再询问一次是否安装输入助手。输入助手是
   一个 Floe 服务，让服务端的鼠标和键盘也能操作锁屏、UAC 窗口和以管理员身份运行的窗口。
   同一次授权还会让该服务和 Floe 能通过防火墙接收传送鼠标移动的 UDP（规则
   “Floe input helper (UDP)”和“Floe (UDP)”）：Windows 不会询问是否放行服务，而是
   直接丢弃。关闭输入助手时，它的规则也会删除。
   如果拒绝，Floe 会在没有它的情况下运行，设置窗口的**也可操作锁屏和 UAC 窗口**下方会
   说明原因，并提供稍后安装的按钮。不需要它时，取消勾选即可（也可以在设置文件中写入
   `secure_desktop = off`）。
   在 Windows 服务端上，首次安装时也会同样询问是否安装这个服务。任务管理器等以管理员
   身份运行的窗口在前台时，Windows 不让 Floe 读取鼠标和键盘；有了这个服务，这时光标
   也能移到客户端。服务只在这时、而且只在光标位于客户端期间读取鼠标和键盘，并且只交给
   Floe：必须是服务所运行的同一程序（同一版本）的窗口，且位于控制台会话中。即便如此，
   以此账户运行的程序仍可以启动 Floe 并把自己的代码注入其中，从而读取在管理员窗口中
   输入的内容；这项检查只能挡住不做到这一步的程序。更新 Floe 后，如果设置窗口提示服务
   版本不同，请同时更新服务，否则这类窗口在前台时光标又会停在边界。服务端自己的 UAC 窗口、锁屏和
   登录界面照常由服务端的鼠标和键盘操作。服务端设置窗口里的勾选项是**以管理员身份运行的
   窗口在前台时也可操作**。
   在 macOS 上，Floe 会放到 `~/Applications/Floe.app`（用 Homebrew 安装时，就从
   Homebrew 放置的位置运行），登录时通过启动代理启动。macOS 询问时，请在系统设置 >
   隐私与安全性 > 辅助功能中允许 Floe；服务端还要允许输入监控。获得允许之前 Floe 会
   等待，允许后自动重新启动。之后菜单栏里会出现 Floe 图标，可以在它的菜单中查看状态、
   打开设置窗口。Floe.app 还会询问一次能否显示通知。允许后，正在接收的复制内容的通知
   上会有取消按钮（用 Homebrew 安装的 Floe 不是应用包，通知上没有这个按钮）。卸载用
   `~/Applications/Floe.app/Contents/MacOS/floe uninstall`；用 Homebrew 安装的，先
   运行 `floe uninstall`，再运行 `brew uninstall floe`。

   在终端中，`floe install server` 或 `floe install client` 的作用相同（把 `floe` 换成
   下载的文件名；macOS 上为 `./Floe.app/Contents/MacOS/floe install client`）。在
   Windows PowerShell 5.1 中，由于 Floe 不是控制台程序，`> out.txt` 无法保存它的输出；
   请改用 `| Out-File out.txt`，或在 cmd 中运行。

   之后要再次打开设置窗口，请点击托盘图标（GNOME 上：双击，或按中键；macOS 上：在菜单栏
   图标的菜单中选“Floe 设置”）。

桌面会在服务端询问是否允许输入捕获，在客户端询问是否允许远程交互，请允许。在
GNOME 46 上，服务端每次启动都会被询问，而且不共享自己的剪贴板，因为它的输入捕获
门户这两样都不提供。在 KDE Plasma 上，请在该对话框中勾选“without asking next
time”。GNOME 和 KDE Plasma 服务端随后还会再询问一次是否允许远程控制：允许后，从
客户端拖来的文件可以放到服务端上；KDE Plasma 服务端还会在把文件拖到客户端之后按下
Escape，让服务端上的拖动也随之结束。不允许的话，其他功能照常可用。这类服务端若用不了
FUSE（没装 fuse3，或像容器里那样没有 /dev/fuse），从客户端拖来、在拖到目标时还没传完的文件（比如大文件夹）放不到 Dolphin 这类
KDE 程序里：KDE 程序最多只等一秒。GNOME 程序会等到传完。在 GNOME 服务端上，把文件拖到客户端后再
回到服务端，第一次点击只会结束那次拖动。在 X11 会话中不会有任何询问，因为 Floe
使用 X 服务器的 XInput 2 和 XTEST 扩展。托盘菜单里的“关于 Floe”会显示版本、实时
状态和速率，并提供更新。

## 更新

请把服务端和所有客户端都更新到同一版本，版本不同可能无法连接。有电脑运行着其他版本时，
“关于 Floe”窗口、设置窗口和托盘菜单会显示出来，并发出一次通知，说明该更新哪一边。

- 托盘菜单中的**关于 Floe** 会检查并安装新版本，只安装签名核对无误的发布。
- 运行中的 Floe 也会每 6 小时检查一次；如果最近一小时内没有检查过，启动后不久也会
  检查。每个新版本只提示一次：弹出带**更新**按钮的通知，并在托盘菜单中加入
  **更新到 Floe X.Y.Z** 一项。在设置窗口**安装**中的**自动检查更新**里可以关闭，
  或更改间隔（每小时、每 6 小时、每 12 小时、每天、每周）。
- 下载并打开比已安装版本更新的 Floe 时，会先询问是否更新。点**更新**会用它替换已安装的
  Floe 和已开启的输入助手，并从安装位置重新启动；点**仅本次运行**则保留已安装的 Floe。
- 在 Windows 上更新 Floe 时，已开启的输入助手也会通过同一次 UAC 一并更新。如果只有
  输入助手停留在其他版本，会用通知询问是否更新它。
- 用包管理器安装的 Floe 不会自行更新，通知中会给出更新命令（如 `brew upgrade floe`、
  `scoop update floe`）。`.deb` 和 `.rpm` 请从新的发布下载安装包，用与首次相同的方式
  安装。
- 在 macOS 上，旧版本安装在 `~/.local/bin/floe` 的 Floe，会在新版本首次启动时移到
  `~/Applications/Floe.app`。这时 macOS 可能会再次请求辅助功能（服务端还有输入监控）
  和通知权限。

## 设置

运行 `floe settings` 或不带参数运行 `floe`，会打开设置窗口。在这里设置配对密钥和
地址，并像 Synergy 那样把客户端屏幕拖到服务端显示器周围。设置窗口也可以从托盘菜单
打开。保存的内容会立即作用于正在运行的服务端或客户端。服务端和客户端都在该端口上
同时使用 TCP 和 UDP：请在服务端放行入站连接，在客户端放行出站连接。

在**这台电脑**的**主题**中，可以让设置窗口和“关于 Floe”窗口以浅色、深色或跟随系统
（默认）显示。服务端的屏幕布局会逐一显示服务端的每台显示器，Linux 和 macOS 服务端也和
Windows 一样；客户端可以放在其中任意一台显示器旁边，也可以放在另一台客户端旁边。
布局可以存成多个方案：在屏幕布局卡片右上角的列表里选一个方案，服务端会立即改用它的
布局。**添加**用当前显示的布局新建方案，铅笔按钮修改正在用的方案的名称，**删除**删掉
这个方案（最后一个不能删）。最多可以建 20 个方案。

在 Windows 上没有 OpenGL 2.0 的环境中（远程桌面、没有显卡驱动的虚拟机等），窗口改用
wgpu 和 Direct3D 12 绘制（没有驱动时用软件渲染器 WARP）。窗口开着时在
本机控制台和远程桌面之间切换，窗口会在原来的位置、带着正在输入的内容重新打开。在同时
提供 Wayland 和 X11 的 Linux 桌面上，先选的那种方式缺少所需的库时，会改用另一种方式
打开窗口。所有
方式都无法绘制时，会用消息框（Linux 和 macOS 上为通知）说明原因，以及如何改在设置
文件中完成设置。

### 设置文件

设置窗口把所有设置保存在一个文本文件里，每行一个 `键 = 值`（`#` 之后是注释）。位置在
Windows 上是 `%APPDATA%\floe\floe.conf`，其他系统上是 `~/.config/floe/floe.conf`
（设置了 `XDG_CONFIG_HOME` 时为 `$XDG_CONFIG_HOME/floe/floe.conf`）。所有键都可以省略。
未知的键、重复的键和无效的值，会连同行号一起报告。

| 键 | 值 |
|---|---|
| `role` | `server` 或 `client` |
| `secret` | 配对字符串 |
| `listen` | 服务端接受连接的地址和端口，默认为 `0.0.0.0:24900` |
| `server` | 客户端要连接的服务端：`HOST` 或 `HOST:PORT` |
| `name` | 服务端摆放这台客户端屏幕时使用的名称，默认为主机名 |
| `side`、`align`、`offset`、`server_monitor` | 服务端上不论名称、放置客户端的位置，依次为：`left`、`right`、`top`、`bottom` 之一；`proportional`（默认）、`top`、`center`、`bottom` 之一；沿该边平移的像素数；服务端显示器的编号 |
| `client.NAME.side`、`.of`、`.align`、`.offset`、`.server_monitor` | 服务端上名为 NAME 的客户端的位置：取值同上，`of` 为 `server`（默认）或另一台客户端的 NAME |
| `language` | `en`、`ko`、`ja`、`zh-CN`、`zh-TW`、`de`、`fr`、`es` 或 `system`（默认） |
| `theme` | `system`（默认）、`light` 或 `dark` |
| `notify` | `on`（默认）或 `off`：文件复制的通知 |
| `max_copy_size` | 从其他电脑接收的最大复制大小（如 `64G`），或 `off`（默认） |
| `secure_desktop` | `on`（默认）或 `off`：Windows 输入助手 |
| `update_check` | `on`（默认）或 `off`：自动检查新版本 |
| `update_check_every` | 检查间隔：`6h`（默认），或 `1h`、`1d`、`1w` 这样以小时、天、周为单位的值 |

布局方案另外存放在同一文件夹的 `profiles.conf` 里，格式同样是 `key = value`：
`profile` 是正在用的方案的名称（上面那些布局键就是它的布局；不写时为 `default`），
`profile.NAME.KEY` 是其他方案的布局，在上面的键前加 `profile.NAME.`，如
`profile.Home.side`、`profile.Home.client.laptop.side`。只有设置窗口读这个文件：
服务端从 `floe.conf` 读正在用的布局，所以 `floe.conf` 里不会有旧版 Floe 不认识的
方案键。开发版写进 `floe.conf` 的方案键，会在第一次读取时移到 `profiles.conf`。

## 工作原理

<p align="center"><img src="assets/how-it-works.zh-CN.svg" alt="Floe 的工作方式：服务端捕获鼠标和键盘，通过 UDP 发送光标，通过 TCP 发送按键、剪贴板和文件到客户端" width="860" /></p>

客户端通过 TCP 连接服务端的 24900 端口。双方不发送配对密钥，就能互相证明持有同一个
配对密钥，并派生出仅用于本次连接的密钥。接着，服务端用自己独有的密钥为这次连接
签名。这个密钥在首次运行时生成，存放在设置文件旁的 `server.key` 中。客户端只接受
配对字符串中所写密钥对应的服务端，因此持有配对密钥的其他电脑（比如另一台客户端）
无法代替服务端应答。只含配对密钥的配对字符串（在客户端上生成，或由较早的 Floe
生成）会接受第一个持有该密钥的服务端，之后只接受它（记录在设置文件旁的
`known_servers` 中）。如果服务端密钥变了，例如连同设置一起删除后重新安装，客户端
就不再连接，并提示服务端的身份已更改。请在服务端的设置窗口中复制配对字符串，重新
粘贴到每台客户端。光标在客户端上时，服务端通过 UDP 把光标位置发到相同编号的端口，并且从客户端所连接的那个
服务端地址发出。因此即使服务端有多个地址（例如本地网络之外还连着 VPN），客户端的防火墙
也会把它当作客户端所发 keepalive 的应答而放行。
客户端只保留收到的最新位置，并通过系统自带的输入 API 把光标放到那里。按住按钮时，
同时到达的位置也会一起放入，以不让最新位置晚于 0.5 毫秒为限，使绘图程序里画出的
线条保持形状。按键、按钮、
滚轮和剪贴板走 TCP 连接，复制的文件走旁边的第二条连接。

## 构建

Floe 是一个 Rust 工作区（Rust 2024 edition）。

```sh
make                 # build for this system: target/release/floe
make test            # run the tests
make update          # update the dependencies
make release         # build, sign and publish the release (see below)
```

当 `Cargo.toml` 中版本对应的标签 `vX.Y.Z` 位于 HEAD 且已推送后，`make release` 会
发布该版本。Windows 程序在 Debian 12 容器中构建，Linux 程序在 Debian 11 容器中
构建，因此 Linux 程序可以在 glibc 2.31 及更高版本上运行。macOS 程序取自 CI 为该
标签构建的结果。随后用发布密钥（`RELEASE_SIGNING_KEY`，默认为
`~/floe/floe-jolla.key`）为 `SHA256SUMS`（第一行为 `# floe vX.Y.Z`）签名，生成
`SHA256SUMS.sig`。需要 Docker、`gh`，以及通过 `RELEASE_NOTES=<文件>` 提供的发布说明。
信息窗口中的更新只安装签名和版本行都核对无误的发布。`make` 生成开发版构建，其更新
不检查签名；设置了 `FLOE_LATEST` 时，开发版构建会改为查询它（与 GitHub latest release
API 格式相同的 `file://` JSON，下载 URL 也是 `file://`）而不是 GitHub，这样没有新发布也能
测试更新。

在 Mac 上，安装 Xcode 命令行工具（`xcode-select --install`）后即可使用同样的命令。

Windows 程序使用 GNU 工具链构建，可以在 Windows 上原生构建，也可以从 Linux 交叉构建：

```sh
rustup target add x86_64-pc-windows-gnu    # and mingw-w64 for the linker
cargo build --release --target x86_64-pc-windows-gnu -p floe
```

## 许可证

Apache License 2.0。见 [LICENSE](LICENSE)。
