<p align="center">
  <img src="assets/floe-512.png" alt="Floe 아이콘: 얼음덩이에서 다른 얼음덩이로 건너뛰는 커서" width="200" />
</p>

<h1 align="center">Floe</h1>

<p align="center">폴링 레이트가 높은 마우스를 위해 만든, 지연이 낮고 픽셀 단위로 정확한 KVM.</p>

<p align="center"><a href="README.md">English</a> | 한국어 | <a href="README.ja.md">日本語</a> | <a href="README.zh-CN.md">简体中文</a></p>

<p align="center">
  <a href="https://github.com/jollaman999/floe/releases/latest"><img src="https://img.shields.io/github/v/release/jollaman999/floe?color=0969da" alt="Latest release" /></a>
  <a href="https://github.com/jollaman999/homebrew-floe"><img src="https://img.shields.io/badge/Homebrew-jollaman999%2Ffloe-2da44e?logo=homebrew&logoColor=white" alt="Homebrew tap" /></a>
  <a href="https://github.com/jollaman999/scoop-floe"><img src="https://img.shields.io/scoop/v/floe?bucket=https%3A%2F%2Fgithub.com%2Fjollaman999%2Fscoop-floe&label=Scoop&color=0284c7" alt="Scoop bucket" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/jollaman999/floe?color=1a7f37" alt="License" /></a>
</p>

<p align="center">
  <img src="docs/kvm.ko.gif" alt="Windows 컴퓨터의 마우스와 키보드 하나로 Ubuntu 컴퓨터까지 씁니다. 설정 창에서 화면을 배치하고, 어긋난 가장자리를 넘고, 텍스트·이미지·파일을 복사해 붙여넣고 끌어 넘깁니다" width="900" />
</p>

**Floe는 마우스와 키보드 하나를 여러 대의 컴퓨터에서 함께 쓰는 프로그램입니다.**
마우스와 키보드가 꽂힌 컴퓨터가 서버가 되고, 나머지 컴퓨터는 각각 클라이언트를
실행합니다. 커서를 서버 화면 가장자리 너머로 그대로 옆으로 넘기면 그쪽에 놓인 컴퓨터의
화면으로 이어지고, 키보드도 커서를 따라갑니다. 다시 옆으로 넘기면 돌아옵니다. 한 컴퓨터에서
복사한 텍스트, HTML, 이미지, 파일은 다른 컴퓨터에 붙여넣을 수 있고, 파일은 끌어서 넘길 수도 있습니다.

초당 천 번 이상 보고하는 마우스를 위해 만들었습니다. 서버의 마우스가 움직이면
그 이동을 바로 전달합니다. 컴퓨터 사이에서 이동을 붙잡아 두었다가 나중에
한꺼번에 보내는 단계는 없습니다.

서버와 클라이언트는 다음 환경에서 실행됩니다.

- Windows 10, 11
- Wayland의 Linux: GNOME 46 이상(Ubuntu 24.04 이상), KDE Plasma 6.1 이상(클립보드는 클라이언트가 Plasma 6.6, 서버가 6.7부터). GNOME 45는
  권한 대화상자에서 "이 선택 기억하기"를 해제하면 됩니다. Ubuntu 22.04처럼 그보다
  오래된 GNOME에는 Floe에 필요한 포털이 없으니 X11 세션("Ubuntu on Xorg")으로
  로그인하세요.
- wlroots 데스크톱(Sway, Hyprland 등)의 Linux: 그 데스크톱의 Wayland 프로토콜을
  바로 쓰므로 따로 설정할 것이 없습니다. Sway에서 시험했고, Hyprland에서는 클라이언트를 시험했습니다.
- Linux X11 세션(Xfce, Cinnamon, MATE 등): 클립보드로 텍스트·HTML·이미지와
  복사한 파일을 주고받습니다. 가상 X 디스플레이에서 시험했습니다.
- macOS: CI에서 빌드와 단위 테스트를 거쳤고, 실제 Mac에서는 아직 시험하지
  않았습니다.

서버 하나가 클라이언트 여러 대를 동시에 받습니다. Floe는 자체 프로토콜을 쓰는
프로그램이라 Synergy, Deskflow, Input Leap과는 함께 쓸 수 없습니다.

## 이름

floe는 바다 위를 떠다니는 납작한 얼음판입니다. 컴퓨터 한 대 한 대가 얼음판이고,
커서는 한 얼음판에서 다음 얼음판으로 건너뛴 뒤 얼음이 계속 이어진 것처럼 미끄러져
갑니다. 그 사이에 속도를 늦추는 것은 아무것도 없습니다. 아이콘이 보여 주는 것이
이것입니다. 이름은 짧고 명령어로 입력하기 쉬우며, 커서가 컴퓨터 사이를 자유롭고
부드럽게 오간다는 Floe의 목표를 담고 있습니다.

## 무엇이 다른가

| | Deskflow(와 그 기반의 Synergy) | Lan Mouse | Floe |
|---|---|---|---|
| 커서 이동 | TCP, 순서 보장: 이동마다 새 위치를 보내고, 패킷 하나가 늦으면 그 뒤의 이동이 모두 기다립니다 | UDP(DTLS): 이동마다 마지막 위치에서의 변위(step)를 패킷 하나로 보냅니다 | UDP: 이동마다 새 위치를 보내서, 늦거나 사라진 패킷이 다른 것을 막지 않고 다음 패킷이 그냥 대체합니다 |
| 바쁜 데스크톱 | 입력이 이미 더 도착해 있으면 클라이언트가 가장 최신 위치로 건너뜁니다. 네트워크에서 지연된 이동은 늦은 패킷을 여전히 기다립니다 | 이동을 합치지 않고 전부 순서대로 재생하며, 사라진 패킷의 변위는 잃어버립니다 | 클라이언트가 뒤처지면 데스크톱에는 가장 최신 위치만 넘기고, 사라진 패킷 뒤에서 기다리는 것은 없습니다 |
| 키, 버튼 | TCP, 이동과 같은 연결 | UDP, 이동과 같은 채널로 보내며 재전송 없음 | TCP, 순서 보장, UDP 이동 옆의 별도 연결을 사용하므로 키가 빠지거나 반복되지 않습니다 |
| 암호화 | TLS, 기본으로 켜짐, 상대 컴퓨터의 인증서 지문을 확인 | DTLS, 항상 켜짐. 받는 컴퓨터는 직접 승인한 지문만 받아들이지만, 보내는 쪽은 받는 쪽의 인증서를 확인하지 않음 | 항상 암호화: 같은 페어링 시크릿을 가진 컴퓨터끼리만 연결되고(CPace라서 녹화한 연결로는 시크릿을 추측할 단서를 얻지 못함), 서버는 자기만의 키로 자신을 증명해 시크릿을 가진 다른 컴퓨터가 서버인 척할 수 없으며, 연결할 때마다 새 키를 만들어 키 입력(TCP)과 커서 이동(UDP)을 모두 ChaCha20-Poly1305로 암호화 |
| 클립보드 | 텍스트, HTML, 이미지. Wayland에서는 텍스트와 이미지만, 그것도 데스크톱 포털이 클립보드 접근을 허용할 때만 | 없음(README에서 아직 미해결 항목) | 텍스트, HTML, 이미지를 양방향으로(GNOME 50까지의 서버는 자기 클립보드를 공유할 수 없음: 입력 캡처 포털이 클립보드를 제공하지 않음) |
| 파일 | Deskflow에는 없음(예전 Synergy 파일 전송 메시지는 정의만 남아 있고 동작하지 않음). Synergy 4(얼리 액세스, 유료 등급)에서 파일 전송이 추가됨 | 없음 | 파일 관리자 사이에서 복사해 붙여넣거나 화면 가장자리 너머로 끌어다 놓기, SHA-256으로 검증 |
| Wayland의 Linux | InputCapture와 RemoteDesktop 포털을 통해 GNOME 46+, KDE Plasma 6.1+(클립보드는 GNOME 50, Plasma 6.7.1부터만), wlroots 데스크톱에서는 서버 없음 | GNOME 45+, KDE Plasma 6.1+, Sway, Hyprland 등 wlroots 데스크톱 | GNOME 45+, KDE Plasma 6.1+, Sway·Hyprland 같은 wlroots 데스크톱, 서버와 클라이언트 |
| X11의 Linux | 서버와 클라이언트 | 수신 쪽만 | 서버와 클라이언트 |
| 화면 배치 | 화면이 서로를 둘러싸는 방식 | 클라이언트마다 왼쪽, 오른쪽, 위, 아래 | 설정 창에서 실제 놓인 대로 끌어 배치(어긋나거나 크기가 달라도 그대로), 클라이언트끼리도 나란히 둘 수 있음 |
| 라이선스 | GPL-2.0(Synergy: 상용) | GPL-3.0 | Apache-2.0 |

Deskflow와 Lan Mouse 항목은 2026년 12월에 소스 코드(Deskflow v1.27.0, Lan Mouse v0.11.0)로 확인했고, 지원하는 데스크톱 버전은 각 README와 메인테이너의 글을 따랐습니다. Synergy는 Deskflow의 상용 빌드이고, 오래된 포크인 Input Leap(2026년에 아카이브됨)과 Barrier(더는 유지보수되지 않음)는 뺐습니다.

### 커서 지연

<p align="center"><img src="docs/latency-windows.svg" alt="Windows 11 서버에서 Ubuntu 26.04 GNOME 클라이언트로 가는 Floe, Deskflow, Lan Mouse의 커서 지연. 1000Hz와 125Hz 마우스, 깨끗한 네트워크, 손실 1%와 흔들림 2ms" width="860" /></p>

두 컴퓨터 사이에서 쟀습니다. Windows 11 서버와 Ubuntu 26.04 GNOME(Wayland)
클라이언트가 같은 2.5Gbit 유선 LAN에 있고, 두 화면 모두 3840x2160이며(Floe는
이동 거리를 서버 화면 대비 클라이언트 화면 크기의 비율로 맞추므로, 크기가 같으면
서버의 1픽셀이 클라이언트에서도 1픽셀입니다), 도구마다 자체 빌드를 썼습니다.
1000Hz 마우스와 깨끗한 네트워크에서는 세 도구의 중앙값 차이가 0.2ms 안쪽이고,
Floe와 Lan Mouse(0.40ms, 0.42ms)의 차이는 두 컴퓨터의 시계를 맞춘 오차 범위
안입니다. 125Hz 마우스에서는 Floe의 중앙값이 가장 낮습니다(Floe 0.60ms,
Lan Mouse 0.70ms, Deskflow 1.76ms). Floe 클라이언트는 커서가 그 위에서
움직이는 동안 1ms마다 깨어나서, 8ms 간격의 이동 사이에 프로세서가 깊은 절전
상태로 내려가지 않게 합니다. 손실 1%와 흔들림 2ms에서는 두 마우스 모두
중앙값과 99번째 백분위수에서 Floe가 가장 낮습니다.

## 주요 기능

- 화면 가장자리 넘나들기: 커서를 정해 둔 가장자리 너머로 그대로 옆으로 넘기면
  옆 컴퓨터로 이어지고, 다시 넘기면 돌아옵니다. 커서가 클라이언트에 있는 동안 서버의 커서는
  그 자리에 머물고, 마우스와 키보드 입력은 모두 클라이언트로 갑니다.
- 실제 놓인 대로 배치: 설정 창에서 각 화면을 책상 위에 놓인 모양대로 끌어다
  놓습니다. 조금 높거나 낮아도, 크기가 달라도, 옆으로 반쯤 어긋나 있어도 됩니다.
  커서는 떠난 자리와 맞닿는 지점으로 넘어가므로, 큰 모니터에서 작은 모니터로
  가거나 서로 어긋난 모니터 사이를 오가도 한 책상처럼 이어집니다.
- 여러 클라이언트: Synergy처럼 클라이언트 여러 대를 한꺼번에 쓸 수 있습니다.
  클라이언트는 서버 옆에도, 다른 클라이언트 옆에도 둘 수 있습니다. 키, 버튼,
  휠은 커서가 있는 클라이언트에만 보냅니다. 다른 클라이언트로 넘어갈 때 떠나는
  쪽에서 누르고 있던 키와 버튼은 뗀 것으로 처리합니다.
- 키보드: 물리 키를 그대로 보내므로 각 컴퓨터는 자기 키보드 배열로 입력합니다.
  한/영 키와 한자 키도 보냅니다.
- 클립보드: 텍스트, HTML, 이미지를 양쪽으로 주고받습니다. 연결되면 바로
  시작되고, 한 클라이언트에서 복사한 내용은 서버와 다른 모든 클라이언트에서
  붙여넣을 수 있습니다. 비밀번호 관리자가 비밀로 표시해 복사한 비밀번호는
  보내지 않습니다(KeePassXC, Bitwarden 데스크톱 앱, Chrome과 Firefox에 들어 있는 비밀번호 관리자가 그렇게 표시합니다).
  Chrome·Firefox의 시크릿 창(사생활 보호 창)에서 복사한 것도 브라우저가 같은 표시를
  붙이므로 보내지 않습니다(macOS의 Chrome은 제외). 다른 것을 복사하기 전까지는
  같은 텍스트를 표시 없이 다시 복사해도 보내지 않습니다. 한쪽에서 복사했다가
  비운 내용(비밀번호 관리자가 잠시 뒤 지우는 것 등)은 다른 쪽 클립보드에서도
  지워집니다. 그 사이 그쪽에서 다른 것을 복사했으면 그대로 둡니다. KDE의
  Klipper는 비워진 클립보드를 바로 되돌려 놓아, KDE에서는 지운 내용이 그대로
  남습니다. GNOME도 Floe가 비운 클립보드를 되돌려 놓아, 상대 쪽에서 비운 내용이
  GNOME에는 그대로 남습니다(GNOME에서 비우면 상대 쪽에서도 지워집니다).
- 파일과 폴더: 한쪽 파일 관리자에서 복사하고 다른 쪽 파일 관리자에서
  붙여넣으세요. 복사하는 순간 보내기 시작합니다. 키 입력이 밀리지 않도록 따로
  연결을 열어 보내고, 크기는 받는 쪽 디스크의 여유 공간까지만 제한되며, 받은 뒤 SHA-256으로 확인합니다.
  FUSE가 있는 Linux에서는 받는 중에도 클립보드에 올라오므로 터미널에서도 받을 수
  있습니다. `wl-paste -t text/uri-list`(Wayland)나
  `xclip -selection clipboard -o -t text/uri-list`(X11)가
  `file:///run/user/<uid>/floe/stream/paste/<id>/<이름>`을 출력하고, 그 경로에서
  `cp`하면 받는 대로 복사됩니다. `cp`가 1 MiB 이상 읽은 뒤 멈추면 3초 뒤에 받기도
  취소됩니다. 이 폴더는 파일이 다 읽히고 클립보드에 다른 것이 올라오면 사라집니다.
- 바로 돌아오기: 서버에서 Scroll Lock을 누르면 커서가 곧장 서버로 돌아옵니다.
  Mac에서는 PC 키보드의 Scroll Lock이 F14로 잡히므로 F14를 누르면 됩니다.
- 연결이 끊기면: 클라이언트에서 누르고 있던 키와 버튼을 모두 떼고, 서버는
  마우스를 다시 씁니다. 클라이언트는 계속 다시 연결합니다. 서버가 응답하지 않게
  되어도 클라이언트가 몇 초 안에 알아챕니다.
- 권한은 한 번만: GNOME과 KDE Plasma에서 클라이언트는 데스크톱 제어 권한을 한 번
  묻고 그 답을 기억합니다. 다음부터는 묻지 않습니다.
- 설정 창과 트레이 아이콘: 여덟 가지 언어를 지원하고, 바꾼 설정은 다시 시작하지
  않아도 바로 적용됩니다. 업데이트는 트레이 메뉴의 "Floe 정보"에서 받습니다.

## 빠른 시작

1. [최신 릴리즈](https://github.com/jollaman999/floe/releases/latest)에서 각
   컴퓨터에 맞는 프로그램을 내려받습니다.

   | 시스템 | 파일 |
   |---|---|
   | Windows 10, 11 (x86_64) | `floe-windows-x86_64.exe` |
   | Linux x86_64 (glibc 2.31 이상) | `floe-linux-x86_64` |
   | Apple 실리콘 Mac | `floe-macos-aarch64.app.zip` (Floe.app) |
   | Intel Mac | `floe-macos-x86_64.app.zip` (Floe.app) |
   | Ubuntu, Debian (x86_64) | `floe_X.Y.Z_amd64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora, openSUSE (x86_64) | `floe-X.Y.Z-1.x86_64.rpm` |

   릴리즈의 `SHA256SUMS`에 각 파일의 체크섬이 있습니다. 모든 컴퓨터에서 같은
   버전의 Floe를 쓰세요. 버전이 다르면 연결되지 않을 수 있습니다.

   패키지 관리자로 설치해도 됩니다. 그러면 `floe` 명령으로 실행됩니다.

   | 시스템 | 명령 |
   |---|---|
   | macOS, Linux x86_64 ([Homebrew](https://brew.sh)) | `brew install jollaman999/floe/floe` |
   | Windows ([Scoop](https://scoop.sh)) | `scoop bucket add floe https://github.com/jollaman999/scoop-floe` 다음 `scoop install floe` |
   | Ubuntu, Debian (위의 `.deb`) | `sudo apt install ./floe_X.Y.Z_amd64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora (위의 `.rpm`) | `sudo dnf install ./floe-X.Y.Z-1.x86_64.rpm` |
   | openSUSE (위의 `.rpm`) | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.x86_64.rpm` |

   이렇게 설치했다면 아래의 파일 이름 대신 `floe`를 실행합니다. `.deb`나
   `.rpm`으로 설치했다면 새 릴리즈의 패키지를 내려받아 같은 방법으로 설치해서
   업데이트합니다.

2. 내려받은 프로그램을 실행합니다.

   - Windows: `.exe` 파일을 더블 클릭합니다.
   - Linux: 실행 권한을 주고 실행합니다.

     ```sh
     chmod +x floe-linux-x86_64
     ./floe-linux-x86_64
     ```

     파일 관리자에서 더블 클릭하면 프로그램이 실행되지 않을 수 있습니다.
   - macOS: Floe.app 을 풀고, 브라우저가 내려받은 파일에 붙이는 격리 표시를
     지운 뒤 터미널에서 실행합니다. 격리 표시가 붙은 채로는 Apple 공증을 받지 않은
     프로그램을 macOS가 실행하지 않습니다.

     ```sh
     ditto -x -k floe-macos-aarch64.app.zip .
     xattr -dr com.apple.quarantine Floe.app
     ./Floe.app/Contents/MacOS/floe
     ```

     Intel Mac에서는 파일 이름이 `floe-macos-x86_64.app.zip`입니다. Safari 가 이미
     풀어 두었으면 `xattr` 줄부터 합니다. `curl`로 받은 파일에는 격리 표시가 없어
     `xattr`가 `No such xattr`라고 하는데, 무시해도 됩니다. 프로그램 하나짜리 파일
     (`floe-macos-aarch64`, `floe-macos-x86_64`)도 릴리스에 계속 있습니다.
     `chmod +x` 로 실행 권한을 주고 `xattr -d com.apple.quarantine` 으로 격리 표시를
     지운 뒤 같은 방법으로 실행합니다. 설치하면 Floe.app 으로 놓입니다. 그 파일이
     그 버전 릴리스의 프로그램이면(체크섬이 `SHA256SUMS` 에 있는 것) 같은 버전 릴리스의
     Floe.app 을 업데이트와 같은 확인을 거쳐 내려받아 쓰고, 소스에서 빌드한 것처럼
     그렇지 않으면 그 둘레에 Floe.app 을 만듭니다. 이렇게 만든 묶음은 macOS 가 봉인된
     것으로 보지 않습니다.

3. 설정 창이 열립니다.

   - **이 컴퓨터**에서 마우스가 있는 컴퓨터는 **서버**를, 나머지 컴퓨터는
     **클라이언트**를 고릅니다.
   - **페어링**: 서버에서 **새로 만들기**와 **복사**를 누르고, 각 클라이언트에
     붙여넣습니다. 서버에서 만든 페어링 문자열에는 서버 키의 지문도 들어
     있습니다.
   - 서버의 **화면 배치**: 각 클라이언트의 상자를 커서가 빠져나가는 화면
     가장자리 옆으로 끌어다 놓습니다.
   - 클라이언트의 **연결**: 서버 주소와, 서버가 그 화면을 배치할 때 쓰는 이름을
     입력합니다. 이름을 비워 두면 호스트 이름을 씁니다.

   변경 사항은 자동으로 저장되고 바로 적용됩니다. 실행에 필요한 값(페어링 시크릿,
   서버라면 클라이언트 위치, 클라이언트라면 서버 주소)이 채워지면 Floe가 트레이
   아이콘과 함께 바로 시작합니다. 나중에 내려받은 파일을 다시 실행해도 같은 방식으로
   시작하고, 설정 창이 함께 열립니다.

4. **설치**에서 **설치** 버튼을 누릅니다. Floe가 정해진 위치에 복사되고 바로
   트레이 아이콘과 함께 시작되며, 이후 로그인할 때마다 시작됩니다(**로그인할 때
   시작**으로 끄고 켤 수 있습니다). Windows 서버에서는 설치할 때 UAC로 Floe가
   방화벽을 통과하도록 한 번 허용해야 합니다. 허용 대상은 서버 포트(설정에서
   바꾸지 않았다면 24900번)의 TCP와 UDP이고, 개인·도메인·공용 네트워크 모두에서
   허용됩니다. 포트를 바꾼 뒤에는 **다시 설치**를 누르세요.
   macOS에서는 Floe가 `~/Applications/Floe.app`에 놓이고, 런치 에이전트
   (`~/Library/LaunchAgents/io.github.jollaman999.floe.plist`)로 로그인할 때
   시작됩니다. 이제 터미널 안에서 돌지 않으므로, macOS가 물으면 시스템 설정 >
   개인정보 보호 및 보안 > 손쉬운 사용에서 Floe 자체를 허용하고, 서버라면 입력
   모니터링도 허용하세요. Floe.app 은 알림을 보여도 되는지도 한 번 묻습니다.
   허용하면 받는 중인 복사의 알림에 취소 버튼이 붙습니다. macOS에는 아직 트레이
   아이콘이 없으므로 설정 창은 `~/Applications/Floe.app/Contents/MacOS/floe settings`로
   열고, 제거는 `~/Applications/Floe.app/Contents/MacOS/floe uninstall`로 합니다.
   Floe 0.1.x 는 프로그램을 `~/.local/bin/floe` 에 두었습니다. 새 Floe 는 설치할 때나
   업데이트 뒤 처음 시작할 때 그 설치를 Floe.app 으로 옮기고, 이때 macOS가 손쉬운
   사용과 알림 허용을 한 번 더 물을 수 있습니다(손쉬운 사용 목록의 옛 `floe` 항목은
   지워도 됩니다).

   허용하기 전까지 Floe는 끝나지 않고 기다립니다. 어디서 허용하는지 알림으로
   알려 주고, 허용하면 저절로 다시 시작합니다.
   0.1.3 다음 릴리스부터 macOS 프로그램은 Floe 자체 인증서로 서명됩니다.
   Floe.app(0.2.0 이후)에서 하는 업데이트는 같은 방법으로 서명된 묶음째 바꾸므로
   권한이 유지됩니다. 0.1.x 의 프로그램 하나짜리 설치에서 Floe.app 으로 옮길 때는
   위에 적은 대로 한 번 더 물을 수 있습니다. 0.1.3 이하는 서명되지 않았으므로, 그
   버전에서 처음 업데이트할 때는 macOS가 예전 항목을 인정하지 않습니다. 손쉬운 사용
   목록에서 `floe`를 지우고(− 버튼) 다시 허용하세요.

   터미널에서는 `floe install server` 또는 `floe install client`로 같은 일을
   합니다(`floe` 자리에는 내려받은 파일 이름을 씁니다. macOS 에서는
   `./Floe.app/Contents/MacOS/floe install client`).

   나중에 설정 창을 다시 열려면 트레이 아이콘을 클릭합니다(GNOME에서는 더블 클릭
   또는 가운데 버튼).

데스크톱은 서버에서 입력 캡처를, 클라이언트에서 원격 상호작용을 허용할지 묻습니다.
허용하세요. GNOME 46에서는 서버가 시작할 때마다 묻고 서버 자신의 클립보드는
공유하지 않습니다. 그 입력 캡처 포털이 둘 다 제공하지 않기 때문입니다. KDE
Plasma에서는 그 대화 상자의 "without asking next time"을 선택하세요. KDE Plasma
서버는 원격 제어 허용도 한 번 묻습니다. 파일을 클라이언트로 끌어 놓은 뒤
Escape를 눌러 서버 쪽 끌기도 끝내기 위해서입니다. X11
세션에서는 아무것도 묻지 않습니다. Floe는 X 서버의 XInput 2와 XTEST 확장을
사용합니다. 트레이 메뉴의 Floe 정보에서 버전, 현재 상태, 전송 속도를 볼 수 있고
업데이트도 받을 수 있습니다.

## 설정

`floe settings`를 실행하거나 `floe`를 인자 없이 실행하면 설정 창이 열립니다.
설정 창에서 페어링 시크릿, 주소, 클라이언트 화면 배치를 정합니다. 클라이언트
화면은 Synergy처럼 끌어서 서버 모니터 둘레에 놓습니다. 트레이 메뉴에서도 열 수
있고, 저장한 내용은 실행 중인 서버나 클라이언트에 바로 적용됩니다. 서버와 클라이언트는 모두 그 포트에서 TCP와 UDP를 사용합니다.
서버에서는 들어오는 연결을, 클라이언트에서는 나가는 연결을 허용하세요.

## 동작 방식

<p align="center"><img src="assets/how-it-works.ko.svg" alt="Floe 동작 방식: 서버가 마우스와 키보드 입력을 가로채 커서는 UDP로, 키·클립보드·파일은 TCP로 클라이언트에 보낸다" width="860" /></p>

클라이언트는 서버의 TCP 24900번 포트로 접속합니다. 두 컴퓨터는 페어링 시크릿을
주고받지 않고도 같은 시크릿을 가졌는지 서로 확인하고, 이 연결에서만 쓸 암호화 키를
만듭니다. 이어서 서버는 처음 실행할 때 만들어 설정 옆(`server.key`)에 두는 자기만의
키로 이 연결에 서명하고, 클라이언트는 페어링 문자열에 적힌 키를 가진 서버만
받아들입니다. 그래서 시크릿을 가진 다른 컴퓨터(예: 다른 클라이언트)가 서버 대신
응답할 수 없습니다. 시크릿만 든 페어링 문자열(클라이언트에서 만들었거나 이전 Floe가
만든 것)은 시크릿을 가진 첫 서버를 받아들이고, 그 뒤로는 그 서버만 받아들입니다(설정
옆 `known_servers`에 적어 둡니다). 서버를 설정까지 지우고 다시 설치하는 등으로 서버
키가 바뀌면, 클라이언트는 연결하지 않고 서버의 신원이 바뀌었다고 알립니다. 서버
설정 창에서 페어링 문자열을 복사해 각 클라이언트에 다시 붙여넣으면 됩니다. 커서가
클라이언트에 있는 동안 서버는 같은 24900번 포트로 커서 위치를
UDP로 보냅니다. 클라이언트는 가장 최근에 받은 위치 하나만 남기고, 운영체제의 입력
API로 커서를 그 위치로 옮깁니다. 키, 버튼, 휠, 클립보드는 이 TCP 연결로 보내고,
복사한 파일은 따로 여는 두 번째 TCP 연결로 보냅니다.

## 빌드

Floe는 Rust 워크스페이스입니다(Rust 2024 에디션).

```sh
make                 # build for this system: target/release/floe
make test            # run the tests
make update          # update the dependencies
make release         # build, sign and publish the release (see below)
```

`make release`는 `Cargo.toml`의 버전 태그 `vX.Y.Z`가 HEAD에 있고 push된 뒤에
릴리즈를 올립니다. Windows 프로그램은 Debian 12, Linux 프로그램은 Debian 11 컨테이너에서
빌드하므로 Linux 프로그램은 glibc 2.31 이상에서 실행되고, macOS 프로그램은 CI가 그 태그로
빌드한 것을 받습니다. 그다음 `SHA256SUMS`(첫 줄 `# floe vX.Y.Z`)를 릴리즈
키(`RELEASE_SIGNING_KEY`, 기본값 `~/floe/floe-jolla.key`)로 서명해
`SHA256SUMS.sig`를 만듭니다. Docker와 `gh`, `RELEASE_NOTES=<파일>`로 준 릴리즈
노트가 필요합니다. 정보 창의 업데이트는 서명과 버전 줄이 맞는 릴리즈만
설치합니다. `make`는 개발용 빌드를 만들며, 이 빌드의 업데이트는 서명을 확인하지
않습니다.

Mac에서는 Xcode 명령줄 도구(`xcode-select --install`)를 설치하면 같은 명령으로
빌드됩니다.

Windows 프로그램은 GNU 툴체인으로 빌드합니다. Windows에서 직접 빌드해도 되고 Linux에서
크로스 빌드해도 됩니다.

```sh
rustup target add x86_64-pc-windows-gnu    # and mingw-w64 for the linker
cargo build --release --target x86_64-pc-windows-gnu -p floe
```

## 라이선스

Apache License 2.0. [LICENSE](LICENSE)를 보세요.
