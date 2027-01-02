<p align="center">
  <img src="assets/floe.svg" alt="Floe 아이콘: 얼음덩이에서 다른 얼음덩이로 건너뛰는 커서" width="200" />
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
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/kvm.ko-0.4.2-dark.gif" />
    <img src="docs/kvm.ko-0.4.2.gif" alt="Windows 컴퓨터의 마우스와 키보드 하나로 Ubuntu(GNOME) 컴퓨터와 그 옆에 이어 붙인 Mac(macOS 26)까지 씁니다. 설정 창에서 Mac을 추가해 Ubuntu 옆에 놓고, 배치 프로필을 바꿨다가 되돌립니다. Windows에서 복사한 글을 Ubuntu와 Mac에 붙여넣고, 서버 키보드로 양쪽에 입력하고, 이미지를 양쪽에 붙여넣고, 파일을 양쪽에 끌어 놓습니다. 이어서 Ubuntu에 모니터를 하나 더 연결하면 설정 창이 곧바로 두 대로 그리고, 커서가 Ubuntu 모니터 두 대를 지나 Mac까지 갔다가 돌아옵니다. 설정 창에서 Ubuntu를 나눠 서버를 그 모니터 두 대 사이에 두고, 글·입력·이미지·파일을 양쪽 모니터와 Mac에 다시 보여 줍니다" width="900" />
  </picture>
</p>

**Floe는 마우스와 키보드 한 벌을 여러 컴퓨터에서 함께 씁니다.** 커서를 화면
가장자리 밖으로 밀면 옆 컴퓨터로 넘어가고, 키보드도 따라갑니다. 컴퓨터끼리
복사해 붙여넣고, 파일을 끌어 옮길 수 있습니다.

초당 1000번 이상 보고하는 마우스에 맞춰 만들었습니다. 움직임은 생기는 대로 바로
보내고, 모아 두었다가 한꺼번에 보내지 않습니다.

서버와 클라이언트 모두 다음에서 돌아갑니다.

- Windows 10, 11
- Wayland의 Linux: GNOME 46 이상(Ubuntu 24.04 이상), KDE Plasma 6.1 이상.
  클립보드는 클라이언트가 Plasma 6.6, 서버가 6.7부터 됩니다. GNOME 45는 권한
  대화상자에서 "이 선택 기억하기"를 끄면 됩니다. Ubuntu 22.04처럼 더 오래된
  GNOME에서는 X11 세션("Ubuntu on Xorg")으로 로그인하세요.
- wlroots 데스크톱(Sway, Hyprland 등)의 Linux. 따로 설정할 것이 없습니다.
  Sway에서 시험했고, Hyprland에서는 클라이언트를 시험했습니다.
- Linux X11 세션(Xfce, Cinnamon, MATE 등). 가상 X 디스플레이에서 시험했습니다.
- macOS(Apple 실리콘, Intel). 서버로도 클라이언트로도 씁니다. macOS 15와 26에서
  시험했습니다. 손쉬운 사용 권한이 필요하고, 서버라면 입력 모니터링 권한도
  필요합니다.

서버 하나에 클라이언트 여러 대를 함께 연결할 수 있습니다. Floe는 자체 프로토콜을
쓰므로 Synergy, Deskflow, Input Leap과 섞어 쓸 수 없습니다.

## 이름의 유래

floe는 바다에 떠다니는 넓적한 얼음, 곧 유빙을 뜻하는 영어 단어입니다. 컴퓨터를
유빙에 빗대어, 커서가 그 사이를 끊김 없이 넘나든다는 뜻으로 지었습니다. 아이콘도
이 모습을 그린 것입니다. 짧아서 명령어로 치기도 편합니다.

## 무엇이 다른가

| | Floe | Deskflow | Input Leap | Lan Mouse | Mouse Without Borders | Synergy | Logitech Flow |
|---|---|---|---|---|---|---|---|
| 동작 방식 | 마우스는 한 컴퓨터에 연결되어 있고, 그 컴퓨터가 입력을 네트워크로 보냄 | 같음 | 같음 | 같음 | 같음 | 같음 | 마우스를 컴퓨터마다 페어링해 두고, 커서가 넘어갈 때 마우스의 무선 연결을 바꿈(로지텍 자료로 300ms~2초 이상) |
| Windows | 지원 | 지원 | 지원 | 지원 | 지원 | 지원 | 지원 |
| macOS | 지원 | 지원 | 지원 | 지원 | 미지원 | 지원 | 지원 |
| X11의 Linux | 지원 | 지원 | 지원 | 받는 쪽만 | 미지원 | 지원 | 미지원 |
| Wayland의 Linux | GNOME 45+, KDE Plasma 6.1+, wlroots | GNOME 46+, KDE Plasma 6.1+ | 지원 | GNOME 45+, KDE Plasma 6.1+, wlroots | 미지원 | GNOME 46+, KDE Plasma 6.1+ | 미지원 |
| 커서 지연, 1000Hz 중앙값: 깨끗한 네트워크 / 손실 1% | 0.22 / 1.88ms | 0.42 / 2.91ms | 0.41 / 2.93ms | 4.23 / 8.35ms | 0.54 / 2.64ms (가상 머신끼리, 아래 참고) | 측정 안 함 | 측정 안 함(아래 참고) |
| 클립보드 | 텍스트, 이미지 | 텍스트, 이미지 | 텍스트, 이미지 | 없음 | 텍스트, 이미지 | 텍스트, 이미지 | 텍스트, 이미지 |
| 파일 | 복사해 붙여넣기, 가장자리 너머로 끌어 놓기 | 없음 | 끌어 놓기(Windows, macOS) | 없음 | 파일 하나: 복사(100MB까지)나 끌어 놓기 | Synergy 4 Plus, Max | 복사해 붙여넣기 |
| 암호화 | 두 CPU 모두 AES 가속을 지원하면 AES-256-GCM, 아니면 ChaCha20-Poly1305, 항상 켜짐 | TLS 1.2 이상(AES-256-GCM), 기본으로 켜짐 | TLS(AES-256-GCM), 기본으로 켜짐 | DTLS 1.2(AES-128-GCM), 항상 켜짐 | AES-256-GCM, 항상 켜짐 | Synergy 3 Plus, Max에서 TLS 1.2 이상(AES-256-GCM) | 암호화함(방식은 밝히지 않음) |
| 상대 컴퓨터 확인 | 페어링 시크릿(CPace)과 서버 고유 키 | 인증서 지문 | 인증서 지문 | 받는 쪽이 보내는 쪽의 인증서 지문을 확인 | 공유 보안 키 | 인증서 지문. 두 화면에 뜬 코드를 비교 | 네트워크에서 같은 마우스와 페어링된 컴퓨터를 찾음 |
| 라이선스, 가격 | Apache-2.0, 무료 | GPL-2.0, 무료 | GPL-2.0, 무료 | GPL-3.0, 무료 | MIT, 무료(PowerToys에 포함) | 유료: Synergy 3 $49부터, 한 번 결제 | 무료 앱(Logi Options+), Flow 지원 로지텍 마우스 필요 |

- 2027년 1월에 Floe 0.5.0, Deskflow 1.27.0, Input Leap 3.0.3, Lan Mouse 0.12.0,
  PowerToys 0.103과 Synergy·로지텍 웹사이트를 각 프로젝트의 README, 문서,
  소스로 확인했습니다. Synergy 열은 다른 버전을 적지 않았으면 Synergy 3입니다.
  Input Leap 저장소는 보관(archived) 상태이고, Synergy 4는 얼리 액세스입니다.
- 지연은 아래 그래프와 같은 측정이고, 뒤의 수는 손실 1%·흔들림 2ms입니다.
  Input Leap은 3.0.2로, 같은 조건에서 먼저 쟀습니다. Synergy는 재지 않았습니다.
- Mouse Without Borders는 Windows끼리만 되므로 Windows 11 가상 머신 두 대
  사이에서 쟀습니다. 같은 조건의 1000Hz에서 Floe는 0.37 / 2.04ms, Deskflow는
  0.83 / 3.40ms였습니다. 125Hz에서는 깨끗한 네트워크에서 Floe가 가장
  낮았고(0.44ms, Mouse Without Borders 0.79ms), 손실이 있을 때는 Mouse Without
  Borders가 가장 낮았습니다(2.05ms, Floe 2.51ms). 이 값들은 서로만 비교하세요.
- Logitech Flow는 로지텍의 Easy-Switch로 마우스 자체를 상대 컴퓨터로 옮깁니다.
  네트워크는 컴퓨터를 찾고, 전환하고, 복사한 내용을 보내는 데 씁니다. 넘어간
  뒤에는 마우스가 그 컴퓨터와 직접 통신하므로, 이동을 네트워크로 보내는 시간을
  잰 여기의 지연은 해당하지 않습니다. 대신 커서가 넘어갈 때 기다립니다. 마우스가
  한 컴퓨터와 연결을 끊고 다른 컴퓨터에 연결하며, 그동안 커서가 멈춥니다.
  로지텍은 다시 연결되는 시간을
  [블루투스는 2초 넘게, Logi Bolt 수신기는 300ms](https://www.logitech.com/content/dam/logitech/en/business/pdf/logi-bolt-usb-c-receiver-whitepaper.pdf)로
  밝히고 있습니다. 직접 재지는 않았습니다. 컴퓨터는 세 대까지 되고, 로그인
  화면에서는 되지 않습니다.
- Deskflow, Input Leap, Synergy는 암호 방식을 OpenSSL에 맡기고, 두 컴퓨터 모두
  TLS 1.3을 쓸 때 OpenSSL은 AES-256-GCM을 고릅니다.
- Wayland의 클립보드: Floe는 클라이언트가 KDE Plasma 6.6, 서버가 6.7부터이고,
  GNOME 50까지의 서버에는 없습니다. Deskflow는 GNOME 50 이상이나 KDE Plasma
  6.7.1 이상이 필요하고, Input Leap에는 없고, Synergy 3은 3.7.1부터 됩니다.
- 모든 도구에서 확인하지 못해 표에서 뺀 것: 1000Hz 마우스의 움직임을 하나씩 따로
  보내는지, 클라이언트의 모니터를 서버 양쪽에 나눠 둘 수 있는지. Floe는 둘 다
  합니다.

Deskflow, Lan Mouse와 더 자세히 비교하면 이렇습니다.

| | Floe | Deskflow(와 그 기반의 Synergy) | Lan Mouse |
|---|---|---|---|
| 커서 이동 | UDP, 이동마다 새 위치. 늦거나 잃은 패킷이 뒤를 막지 않음 | TCP. 패킷 하나가 늦으면 뒤의 이동이 모두 기다림 | UDP(DTLS), 이동마다 움직인 만큼(step). 잃은 step은 사라짐 |
| 키, 버튼 | 따로 연 TCP 연결과 UDP로 함께 보내고 먼저 온 쪽을 씀. 패킷을 잃어도 기다리지 않고, 빠지거나 두 번 들어가지 않음 | TCP, 이동과 같은 연결 | UDP, 이동과 같은 채널, 재전송 없음 |
| 암호화 | 두 CPU 모두 AES 가속을 지원하면 AES-256-GCM, 아니면 ChaCha20-Poly1305, 항상 켜짐 | TLS 1.2 이상(AES-256-GCM), 기본으로 켜짐 | DTLS 1.2(AES-128-GCM), 항상 켜짐 |
| 상대 컴퓨터 확인 | 페어링 시크릿(CPace)과 서버 고유 키 | 인증서 지문 | 받는 쪽이 보내는 쪽의 인증서 지문을 확인. 보내는 쪽은 받는 쪽을 확인하지 않음 |
| 클립보드 | 텍스트, HTML, 이미지, 양방향 | 텍스트, HTML, 이미지. Wayland에서는 포털이 허용할 때 텍스트와 이미지만 | 없음 |
| 복사한 비밀번호 | 비밀로 표시되면 보내지 않음 | 처리 없음 | 없음 |
| 파일 | 복사해 붙여넣기, 가장자리 너머로 끌어 놓기 | Deskflow에는 없음. Synergy 4(유료 등급) | 없음 |
| Wayland의 Linux | GNOME 45+, KDE Plasma 6.1+, wlroots, 서버와 클라이언트 | GNOME 46+, KDE Plasma 6.1+. wlroots에서는 서버 없음 | GNOME 45+, KDE Plasma 6.1+, wlroots |
| X11의 Linux | 서버와 클라이언트 | 서버와 클라이언트 | 받는 쪽만 |
| 화면 배치 | 실제 책상대로 끌어 배치(어긋나거나 크기가 달라도). 클라이언트끼리도 나란히 | 화면끼리 서로 둘러싸는 방식 | 클라이언트마다 왼쪽, 오른쪽, 위, 아래 |
| 라이선스 | Apache-2.0 | GPL-2.0(Synergy: 상용) | GPL-3.0 |

2027년 1월에 Deskflow v1.27.0, Lan Mouse v0.12.0 소스로 확인했습니다. Synergy는
Deskflow의 상용 빌드입니다.

### 커서 지연

<p align="center"><img src="docs/latency-windows.svg" alt="Windows 11 서버에서 Ubuntu 26.04 GNOME 클라이언트로 가는 Floe, Deskflow, Lan Mouse의 커서 지연. 1000Hz와 125Hz 마우스, 깨끗한 네트워크, 손실 1%와 흔들림 2ms" width="860" /></p>

Windows 11 서버에서 2.5Gbit 유선 LAN의 Ubuntu 26.04 GNOME(Wayland) 클라이언트로
쟀습니다. 네 조건 모두에서 Floe의 중앙값과 99번째 백분위수가 가장 낮습니다. Lan
Mouse 0.12.0은 마우스를 raw input으로 읽는데, Windows 11은 이것을 백그라운드
프로그램에 초당 최대 125번만 넘깁니다. 그래서 1000Hz 마우스에서도 커서가 8ms마다
움직였습니다.

## 주요 기능

- 화면 가장자리를 넘어갔다 돌아옵니다. 서버에서 Scroll Lock을 누르면 커서가
  곧장 돌아옵니다(Mac에서는 F14).
- 커서가 원치 않게 넘어간다면 키(Ctrl, Alt, Shift나 직접 지정한 조합)를 누른
  채일 때만, 또는 핫키로만 넘어가게 할 수 있습니다. 핫키로 커서를 다음 화면으로
  바로 옮길 수도 있습니다.
- 화면을 책상 위에 놓인 대로 배치합니다. 높거나 낮아도, 크기가 달라도, 옆으로
  반쯤 어긋나도 됩니다. 커서는 가장자리가 맞닿는 지점으로 넘어갑니다.
- 클라이언트 여러 대를 함께 씁니다. 서버 옆에도, 다른 클라이언트 옆에도 둡니다.
- 모니터가 여러 대인 클라이언트를 서버 양쪽에 나눠 놓을 수 있습니다. 책상
  배치처럼 왼쪽 모니터는 서버 왼쪽에, 오른쪽 모니터는 서버 오른쪽에 둡니다.
- 물리 키를 그대로 보내므로 컴퓨터마다 자기 키보드 배열로 입력합니다. 한/영
  키와 한자 키도 됩니다. Mac 클라이언트에서는 한/영 키가 한국어 입력 소스(시스템
  설정 > 키보드 > 입력 소스에서 추가)와 영문 입력 소스를 오가고, 한자 키는
  Option-Return 처럼 한자 후보를 띄웁니다.
- 클립보드: 텍스트, HTML, 이미지를 양쪽으로 주고받습니다. 비밀번호 관리자가
  비밀로 표시한 비밀번호(KeePassXC, Bitwarden 데스크톱, Chrome·Firefox 비밀번호
  관리자)와 Chrome·Firefox 시크릿 창에서 한 복사는 보내지 않습니다. 복사한 쪽이
  클립보드를 비우면 상대 쪽도 비웁니다.
- 파일과 폴더: 파일 관리자끼리 복사해 붙여넣거나, 가장자리 너머로 끌어 놓습니다.
  어느 두 컴퓨터 사이든 됩니다. 받는 쪽 여유 공간만큼 보낼 수 있고, SHA-256으로
  확인합니다. 수정 시각은 원본 그대로이고, 실행 권한은 Linux와 macOS 사이에서만
  유지됩니다.
- 서버가 잠겨 있으면 커서는 서버에 머뭅니다.
- 원격 세션(원격 데스크톱, xrdp, SSH X 포워딩, macOS 화면 공유)으로 쓰는 동안에는
  멈추고, 알림으로 한 번 알립니다.
- 연결이 끊기면 누르고 있던 키와 버튼을 떼고, 클라이언트가 다시 연결합니다.
- 설정 창과 트레이 아이콘은 여덟 개 언어, 밝은·어두운 테마를 지원합니다. 바꾼
  설정은 바로 적용됩니다.

## 빠른 시작

1. [최신 릴리스](https://github.com/jollaman999/floe/releases/latest)에서 각
   컴퓨터에 맞는 프로그램을 내려받습니다.

   | 시스템 | 파일 |
   |---|---|
   | Windows 10, 11 (x86_64) | `floe-windows-x86_64.exe` |
   | Linux x86_64 (glibc 2.31 이상) | `floe-linux-x86_64` |
   | Windows 11 on Arm (ARM64) | `floe-windows-aarch64.exe` |
   | Linux ARM64 (glibc 2.31 이상) | `floe-linux-aarch64` |
   | Apple 실리콘 Mac | `floe-macos-aarch64.app.zip` (Floe.app) |
   | Intel Mac | `floe-macos-x86_64.app.zip` (Floe.app) |
   | Ubuntu, Debian (x86_64) | `floe_X.Y.Z_amd64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora, openSUSE (x86_64) | `floe-X.Y.Z-1.x86_64.rpm` |
   | Ubuntu, Debian (ARM64) | `floe_X.Y.Z_arm64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora, openSUSE (ARM64) | `floe-X.Y.Z-1.aarch64.rpm` |

   모든 컴퓨터에서 같은 버전을 쓰세요. 릴리스의 `SHA256SUMS`에 체크섬이 있습니다.

   Linux 최소 설치 데스크톱에서 `floe-linux-x86_64`(또는 `floe-linux-aarch64`)의 창이 열리지 않으면 X11·OpenGL
   라이브러리를 설치하세요. 예: Ubuntu에서
   `sudo apt install libx11-xcb1 libxcursor1 libxi6 libgl1 libegl1`.
   libxkbcommon과 libxkbcommon-x11은 설치하지 않아도 됩니다. 시스템에 없으면 Floe에
   들어 있는 것을 씁니다. `.deb`와 `.rpm`은 모두 함께 설치합니다.

   패키지 관리자로 설치해도 됩니다. 이때는 아래 파일 이름 대신 `floe`를 실행합니다.

   | 시스템 | 명령 |
   |---|---|
   | macOS, Linux x86_64·ARM64 ([Homebrew](https://brew.sh)) | `brew install jollaman999/floe/floe` |
   | Windows ([Scoop](https://scoop.sh)) | `scoop bucket add floe https://github.com/jollaman999/scoop-floe` 다음 `scoop install floe` |
   | Ubuntu, Debian (위의 `.deb`) | `sudo apt install ./floe_X.Y.Z_amd64.deb` |
   | RHEL 9+, Rocky Linux 9+, Fedora (위의 `.rpm`) | `sudo dnf install ./floe-X.Y.Z-1.x86_64.rpm` |
   | openSUSE (위의 `.rpm`) | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.x86_64.rpm` |
   | ARM64 Ubuntu, Debian | `sudo apt install ./floe_X.Y.Z_arm64.deb` |
   | ARM64 RHEL 9+, Rocky Linux 9+, Fedora | `sudo dnf install ./floe-X.Y.Z-1.aarch64.rpm` |
   | ARM64 openSUSE | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.aarch64.rpm` |

2. 실행합니다.

   - Windows: `.exe` 파일을 더블 클릭합니다. Scoop으로 설치했다면 따로 실행할 것이
     없습니다. 설치가 끝나면 Floe가 바로 시작하고, 시작 메뉴의
     **Scoop Apps**에 등록됩니다.
   - Linux: 실행 권한을 주고 터미널에서 실행합니다(파일 관리자에서 더블 클릭하면
     실행되지 않을 수 있습니다).

     ```sh
     chmod +x floe-linux-x86_64
     ./floe-linux-x86_64
     ```

   - macOS: [Homebrew](https://brew.sh)가 가장 쉽습니다.

     ```sh
     brew install jollaman999/floe/floe
     floe
     ```

     Homebrew 없이 하려면 Floe.app을 풀고, 브라우저가 붙인 격리 표시를 지운 뒤
     터미널에서 실행합니다.

     ```sh
     ditto -x -k floe-macos-aarch64.app.zip .
     xattr -dr com.apple.quarantine Floe.app
     ./Floe.app/Contents/MacOS/floe
     ```

     - Floe는 서명돼 있지만 Apple 공증은 받지 않았습니다(공증에는 Apple
       Developer ID가 필요합니다). 그래서 격리 표시가 있으면 더블 클릭해도
       macOS가 실행하지 않습니다. Homebrew는 이 표시를 붙이지 않습니다.
     - Intel Mac에서는 파일 이름이 `floe-macos-x86_64.app.zip`입니다.
     - Safari가 이미 풀어 두었다면 `xattr` 줄부터 하세요.
     - `curl`로 받은 파일에는 표시가 없습니다. `No such xattr`는 무시하세요.

3. 설정 창이 열립니다.

   - **연결** 탭에서 마우스가 있는 컴퓨터는 **서버**를, 나머지는
     **클라이언트**를 고릅니다.
   - 같은 탭의 **페어링**: 서버에서 **새로 만들기**와 **복사**를 누르고, 각
     클라이언트에 붙여넣습니다.
   - 클라이언트에서는 같은 탭에 서버 주소와 이 화면의 이름도 넣습니다(비우면
     호스트 이름).
   - 서버의 **화면** 탭: 각 클라이언트의 상자를 커서가 빠져나갈 가장자리 옆으로
     끌어다 놓습니다.

   바꾼 설정은 바로 저장되고 적용됩니다. 필요한 값이 채워지면 Floe가 트레이
   아이콘과 함께 시작합니다.

4. **프로그램** 탭에서 **설치** 버튼을 누릅니다. Floe가 정해진 위치에 복사되어 바로
   시작하고, 로그인할 때마다 시작합니다(**로그인할 때 시작**으로 끌 수 있습니다).
   시스템에 따라 더 묻습니다.

   - Windows 서버: UAC 창이 방화벽 허용을 한 번, 입력 도우미 설치를 한 번
     묻습니다. 도우미가 있으면 관리자 권한으로 실행한 창이 앞에 있어도 커서가
     클라이언트로 넘어갑니다.
   - Windows 클라이언트: UAC 창이 입력 도우미 설치를 한 번 묻습니다. 도우미는
     서버의 마우스와 키보드가 잠금 화면, UAC 창, 관리자 권한으로 실행한 창까지
     닿게 합니다. 거절해도 Floe는 동작하고, 나중에 설정 창에서 설치할 수 있습니다.
   - macOS: 시스템 설정 > 개인정보 보호 및 보안 > 손쉬운 사용에서 Floe를
     허용합니다. 서버라면 입력 모니터링도 허용합니다. macOS 15 이상에서는
     로컬 네트워크의 기기를 찾도록 허용할지 물으면 허용합니다(개인정보 보호 및
     보안 > 로컬 네트워크). 허용하지 않으면 Floe가 연결하지 못합니다.
   - 방화벽이 켜진 macOS 서버: Floe를 허용하도록 관리자 암호를 한 번 묻습니다.

   Scoop이나 winget으로 설치한 Floe에는 **설치** 버튼이 없습니다. 시작 메뉴나
   `floe` 명령으로 열면 같은 방식으로 입력 도우미 설치를 묻고, 전에 거절했다면 묻지
   않습니다. 로그인할 때마다 시작하게 하려면 **프로그램** 탭의 **로그인할 때 시작**을
   켭니다.

   터미널에서는 `floe install server`나 `floe install client`로 같은 일을 합니다
   (`floe` 자리에는 내려받은 파일 이름을 씁니다).

   설정 창을 다시 열려면 트레이 아이콘을 클릭합니다(GNOME에서는 더블 클릭하거나
   가운데 버튼, macOS에서는 메뉴 막대 아이콘의 메뉴에서 Floe 설정). 트레이 메뉴의
   Floe 정보에서 버전, 현재 상태, 전송 속도를 보고 업데이트를 받습니다.

   <details>
   <summary>자세히</summary>

   **Windows 서버의 방화벽**

   - 규칙 "Floe server (TCP)"와 "Floe server (UDP)"가 서버 포트(바꾸지 않았다면
     24900번)의 TCP와 UDP를 개인·도메인·공용 네트워크 모두에 허용합니다.
   - 서버는 시작할 때마다 이 규칙이 있는지, 켜져 있는지, 그 포트를 허용하는지,
     서버로 실행 중인 프로그램을 가리키는지, 그 프로그램을 차단하는 규칙이 없는지
     확인합니다(Windows 자체의 "액세스 허용" 창을 취소하면 Windows가 차단 규칙을
     만듭니다). 맞지 않으면(클라이언트를 서버로 바꿈, 포트를 바꿈, 규칙이 지워짐,
     업데이트로 Floe가 다른 폴더로 옮겨짐) UAC 창으로 다시 묻고, 승인하면 규칙을
     다시 만들고 차단 규칙을 지웁니다.
   - 거절하면 규칙 없이 실행되고, 다음에 시작할 때(다음 로그인이나 Floe를 다시
     시작할 때) 다시 묻습니다.

   **Windows 클라이언트의 입력 도우미**

   - 같은 승인으로 커서 이동을 받을 방화벽 규칙 "Floe input helper (UDP)"와
     "Floe (UDP)"를 넣습니다. 이 규칙이 없으면 Windows가 묻지 않고 버립니다.
     도우미를 끄면 규칙도 지웁니다.
   - 도우미가 켜져 있으면 서버의 마우스와 키보드 입력을 모두 도우미가 넣습니다.
     그래서 관리자 권한 창이 뜨거나 닫혀도 입력이 끊기지 않습니다. 끌어 놓는 파일과
     클립보드는 사용자 계정의 Floe가 맡습니다. 관리자 권한 창이 앞에 있는 동안에는
     끌 때 누르고 떼는 버튼을 도우미가 넣어서, 다른 창과 바탕 화면에 파일을 놓을 수
     있습니다. 그 관리자 권한 창에는 놓이지 않습니다. 양쪽 모두 0.5.0이어야 하고,
     Floe 실행 파일의 이름도 내려받거나 설치한 그대로여야 합니다.
     도우미가 종료되거나 응답이 없으면 입력도 Floe가 이어받습니다. 도우미가 그 직전에
     넣지 못한 키와 클릭도 Floe가 넣습니다. 관리자 권한 창에 친 것은 Floe가 넣지 않고,
     다음 도우미를 1초쯤 기다립니다.
   - 로그인한 뒤에는 사용자 계정의 Floe가 시작될 때까지 바탕 화면의 입력도 도우미가
     넣습니다. Windows가 자동 시작 프로그램을 몇 초 늦게 켜기 때문이고, 길어도 1분입니다.
     로그인할 때 Floe가 시작되도록 해 둔 계정에서만 그렇습니다.
   - 도우미는 서버 주소, 페어링 문자열, 이 클라이언트의 이름을 따로 갖고 있습니다.
     설정 창에서 이 값을 바꾸거나 서버와 클라이언트를 서로 바꾸면 UAC 창이 한 번
     묻고 새 값을 넘깁니다. 거절하면 **프로그램** 탭에 도우미가 아직 이전 설정을
     쓰고 있다는 표시와 다시 시도할 버튼이 나옵니다.
   - 도우미는 Windows 와 관리자만 읽을 수 있는 키를 갖고 있고, 그 키로 서버에 자신이
     도우미임을 증명합니다. 서버는 Windows 클라이언트마다 처음 연결한 도우미의 키를
     기억합니다. 그 도우미가 연결돼 있는 동안 잠금 화면, UAC 창, 관리자 권한 창에 치는
     입력은 그 도우미에게만 가고, 같은 클라이언트 이름으로 연결한 다른 프로그램에는 가지 않습니다.
     서버와 클라이언트가 모두 0.5.0 이어야 합니다. 도우미를 끄면 서버도 그 키를 잊습니다.
     Windows 를 다시 설치하면 도우미의 키가 바뀌어 서버가 받지 않습니다. 이때는
     **프로그램** 탭에 그렇게 표시되고, 서버 설정 창에서 그 클라이언트 옆의 **잊기**를
     누르면 새 도우미를 받습니다.
   - 거절하면 설정 창 **프로그램** 탭의 **잠금 화면과 UAC 창에서도 조작** 아래에
     이유와 나중에 설치할 버튼이 나옵니다.
   - 도우미 없이 쓰려면 그 스위치를 끄거나, 설정 파일에 `secure_desktop = off`를
     넣습니다.

   **Windows 서버의 입력 도우미**

   - 설정 창 **프로그램** 탭의 **관리자 권한 창이 앞에 있을 때도 조작**으로 켜고
     끕니다.
   - 서버 자신의 UAC 창과 잠금·로그인 화면은 원래대로 서버의 마우스와 키보드로
     조작됩니다.
   - Floe를 업데이트한 뒤 설정 창이 도우미 버전이 다르다고 하면 도우미도
     업데이트하세요. 그러지 않으면 그런 창이 앞에 있을 때 커서가 다시 경계에서
     멈춥니다.

   **macOS**

   - Floe는 `~/Applications/Floe.app`에 놓이고(Homebrew로 설치했다면 Homebrew가
     둔 자리), 로그인할 때 런치 에이전트로 시작합니다.
   - 허용하기 전까지 Floe는 기다립니다. 허용하면 저절로 다시 시작하고 메뉴 막대에
     아이콘이 생깁니다.
   - Floe.app은 알림 허용도 한 번 묻습니다. 허용하면 받는 중인 복사의 알림에 취소
     버튼이 붙습니다. Homebrew로 설치한 Floe는 앱 번들이 아니어서 이 버튼이
     없습니다.
   - 서버의 방화벽: 시스템 설정 > 네트워크 > 방화벽 > 옵션의 허용 목록에 Floe를
     넣습니다. 서버는 시작할 때마다 방화벽이 켜져 있으면 Floe를 허용하는지
     확인합니다. 허용하지 않으면(클라이언트를 서버로 바꿈, 나중에 방화벽을 켬,
     목록에서 Floe가 지워졌거나 차단으로 바뀜(macOS 자체의 "들어오는 연결 허용" 창에서
     거부하면 이렇게 됩니다), 업데이트로 Floe가 다른 폴더로 옮겨짐) 관리자 암호를 다시
     묻습니다. 거절하면 허용 없이 실행되고, 다음에 시작할 때(다음 로그인이나 Floe를
     다시 시작할 때) 다시 묻습니다. 거기서 **들어오는 연결 모두 차단**이 켜져 있으면
     묻지 않고, 클라이언트가 연결할 수 없습니다. 끄세요.
   - 제거: `~/Applications/Floe.app/Contents/MacOS/floe uninstall`. Homebrew로
     설치했다면 `floe uninstall` 뒤에 `brew uninstall floe`. 방화벽 허용 목록의
     Floe는 남으니 거기서 지우세요.

   **터미널**

   - macOS에서는 `./Floe.app/Contents/MacOS/floe install client`.
   - Windows PowerShell 5.1에서는 Floe가 콘솔 프로그램이 아니라서 `> out.txt`로
     출력을 저장할 수 없습니다. `| Out-File out.txt`를 쓰거나 cmd에서 실행하세요.

   </details>

Linux의 GNOME·KDE Plasma(Wayland)에서는 데스크톱이 서버에는 입력 캡처를,
클라이언트에는 원격 상호작용을 허용할지 묻습니다. 허용하세요. 파일을 서버에
놓으려면 서버가 이어서 묻는 원격 제어도 허용합니다. X11 세션은 묻지 않습니다.

<details>
<summary>자세히</summary>

- GNOME 46에서는 서버가 시작할 때마다 묻고, 서버 자신의 클립보드는 공유하지
  않습니다. GNOME 46의 입력 캡처 포털이 둘 다 지원하지 않습니다.
- 서버가 도는 중에 데스크톱에서 입력 캡처를 끊으면 트레이에 이유가 나오고,
  30초가 지난 뒤 클라이언트가 새로 접속할 때 다시 묻습니다. 거절할 때마다 이
  간격이 최대 1시간까지 늘어납니다. 권한을 기억하는 데스크톱은 묻지 않을 수
  있습니다.
- KDE Plasma에서는 그 대화 상자의 "without asking next time"을 선택하세요.
  GNOME·KDE Plasma 클라이언트는 한 번 묻고 답을 기억합니다.
- 서버의 원격 제어는 한 번 묻습니다. 허용하면 클라이언트에서 끌어 온 파일을
  서버에 놓을 수 있고, GNOME·KDE Plasma 서버는 파일을 클라이언트로 끌어 놓은 뒤
  Escape를 눌러 서버 쪽 끌기도 끝냅니다. 허용하지 않으면 그렇게 끌어 놓고 돌아온
  뒤 처음 하는 클릭이 듣지 않고, 나머지는 그대로 됩니다.
  서버가 도는 중에 데스크톱에서 원격 제어가 끊기면 다음에 파일을 끌 때 다시
  엽니다. 권한을 기억하지 않는 데스크톱은 이때 다시 묻습니다.
- 이런 서버에서 FUSE를 못 쓰면(fuse3 미설치, 컨테이너처럼 /dev/fuse가 없음),
  큰 폴더처럼 아직 다 오지 않은 파일은 Dolphin 같은 KDE 프로그램에 놓이지
  않습니다. KDE 프로그램은 1초까지만 기다립니다. GNOME 프로그램은 다 올 때까지
  기다립니다.
- GNOME 클라이언트에서는 1초에 1000번보다 자주 보고하는 마우스의 움직임을 1초에
  1000번쯤으로 줄여, 그때마다 가장 새 위치를 넣습니다. 바쁜 프로그램이 이보다 많이
  받으면 GNOME이 멈춘 프로그램으로 보고 클릭을 버리기 때문입니다.

</details>

## 업데이트

서버와 클라이언트를 모두 같은 버전으로 맞추세요. 버전이 다르면 연결되지 않을 수
있습니다. 어느 쪽이 뒤처졌는지는 Floe 정보 창, 설정 창, 트레이 메뉴, 알림이
알려 줍니다.

- 트레이 메뉴의 **Floe 정보**와 설정 창의 **업데이트** 탭에서 버전을 보고, 새
  릴리스를 확인해 설치합니다. 탭에는 바뀐 내용도 나옵니다. 서명이 맞는 릴리스만
  설치합니다.
- 실행 중인 Floe도 6시간마다 확인하고, 최근 1시간 안에 확인하지 않았으면 시작하고
  얼마 뒤에도 확인합니다. 새 버전이 나오면 **업데이트** 버튼이 달린 알림을 띄우고
  트레이 메뉴에 **Floe X.Y.Z 버전으로 업데이트**를 넣습니다. **업데이트** 탭의
  **업데이트 자동 확인**에서 끄거나 주기(1시간, 6시간, 12시간, 하루, 1주)를
  바꿉니다.
- 더 새 Floe를 내려받아 실행하면 먼저 묻습니다. **업데이트**는 설치된 Floe(켜 둔
  입력 도우미도)를 바꾸고 다시 시작합니다. **이번만 실행**은 설치된 것을 그대로
  둡니다.
- 어떤 방법으로 업데이트했든, 새 버전이 처음 시작할 때 업데이트됐다는 알림을 한 번
  띄웁니다.
- Windows에서는 입력 도우미도 Floe와 함께 UAC 창 한 번으로 업데이트합니다.
  `scoop update`나 `winget upgrade`로 업데이트했다면 새 Floe가 시작할 때 UAC 창이
  버전마다 한 번 묻습니다. 도우미만 뒤처지면 알림으로 업데이트할지 묻습니다.
- `.deb`나 `.rpm`으로 설치한 Floe도 스스로 업데이트합니다. 새 릴리스의 패키지를
  내려받아 관리자 비밀번호를 물은 뒤(pkexec) `apt-get`, `dnf`, `zypper`로 설치합니다.
  pkexec가 없거나 비밀번호 창을 취소했거나 설치에 실패하면, 내려받은 패키지를 직접
  설치하는 명령을 알려 줍니다.
- Homebrew, Scoop, winget, AUR로 설치한 Floe는 스스로 업데이트하지 않고, 알림에
  명령(`brew upgrade floe`, `scoop update floe`, `yay -Syu floe-kvm-bin` 등)을 보여 줍니다.
  Scoop은 실행 중인 프로그램을 업데이트하지 않으므로 트레이 메뉴에서 Floe를 먼저
  종료하세요. 업데이트가 끝나면 Scoop이 다시 시작합니다.
- macOS에서 이전 버전이 `~/.local/bin/floe`로 설치한 Floe는 새 버전이 처음 시작할
  때 `~/Applications/Floe.app`으로 옮겨집니다. 이때 손쉬운 사용(서버라면 입력
  모니터링도)과 알림 허용을 다시 물을 수 있습니다.

## 설정

`floe settings`나 인자 없는 `floe`로 설정 창을 엽니다. 트레이 메뉴에서도 열립니다.
저장하면 바로 적용됩니다.

설정은 탭으로 나뉘어 있습니다. 탭에 빨간 점이 있으면 확인할 것이 있다는 뜻입니다.
새 버전이 나왔거나, Windows에서 입력 도우미가 꺼져 있거나 버전이 다르거나 아직 이전
설정을 쓰고 있을 때입니다.

- **연결**: 서버나 클라이언트, 페어링 시크릿, 주소. 서버와 클라이언트 모두 그 포트에서 TCP와 UDP를 씁니다.
  서버에서는 들어오는 연결을, 클라이언트에서는 나가는 연결을 허용하세요.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-connection.ko-0.4.2-dark.gif" />
    <img src="docs/settings-connection.ko-0.4.2.gif" alt="연결 탭: 페어링 시크릿을 보고, 복사하고, 다시 숨깁니다" width="480" />
  </picture>

- 서버의 **화면**: 서버의 모니터가 하나하나 나오고, 클라이언트를 그 둘레나 다른
  클라이언트 옆에 끌어다 놓습니다. 한 번 접속한 클라이언트는 실제 모니터 모양대로
  그리고, 모니터마다 번호와 해상도를 적습니다. 같은 컴퓨터의
  모니터는 이름이 적힌 옅은 판으로 묶습니다. 지금 연결되지 않은 클라이언트는
  마지막으로 본 모니터 모양대로 흐리게 그리고 "연결 안 됨" 이라고 적습니다.
  화면이 많아 작게 보이면 배치 구석의 화살표 버튼으로 큰 창을 따로 띄울 수 있고, 한쪽
  창에서 옮기면 다른 창에서도 같이 움직입니다.
  클라이언트를 오른쪽 클릭하면 그 모니터를 둘로 나눠 서버 양쪽(왼쪽·오른쪽 또는
  위·아래 가운데 모니터를 자를 수 있는 쪽)에 하나씩 붙이거나(배치 아래의
  **나누기**와 같습니다), 이름을 바꾸거나, 붙는 쪽과 옆에 둘 모니터를 바꾸거나, 지울
  수 있습니다. 자리가 막혀 못 나누는 쪽은 흐리게 나오고, 무엇이 막고 있는지 적혀
  있습니다. 이 컴퓨터의 모니터나 빈 곳을 오른쪽 클릭하면 그 자리에 클라이언트를
  추가합니다.
  그 위의 프로필 목록에서 배치를 고르면 서버가 바로 그 배치를 씁니다. **추가**는
  보이는 배치로 새 프로필을 만들고, **이름 수정**은 이름을 고치고, **삭제**는
  지웁니다(마지막 하나는 남습니다). 20개까지 만들 수 있습니다.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-screens.ko-0.4.2-dark.gif" />
    <img src="docs/settings-screens.ko-0.4.2.gif" alt="화면 탭: 이 컴퓨터 오른쪽에 있던 Ubuntu 화면을 왼쪽으로 끌어다 놓고, macos라는 클라이언트를 추가합니다" width="480" />
  </picture>

- 서버의 **커서 전환**: 커서를 화면 끝에서 바로 넘길지, 키(Ctrl, Alt, Shift 또는
  직접 지정한 조합)를 누른 채일 때만 넘길지, 핫키로만 넘길지 고르고, 다음 화면으로
  가는 핫키를 정합니다. 조합은 버튼을 클릭하고 키를 누르면 들어가고, Esc는
  취소입니다.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-switching.ko-0.4.2-dark.gif" />
    <img src="docs/settings-switching.ko-0.4.2.gif" alt="커서 전환 탭: 키를 누른 채로 넘어가게 하고 Shift를 고른 다음, 핫키로만 넘어가게 바꾸고 핫키를 Ctrl+Alt+N으로 정합니다" width="480" />
  </picture>

- **파일**(클라이언트에서는 **입력·파일**): 알림과 한 번에 받을 최대 크기,
  클라이언트에서는 마우스 휠 방향도.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-files.ko-0.4.2-dark.gif" />
    <img src="docs/settings-files.ko-0.4.2.gif" alt="파일 탭: 알림을 껐다 켜고, 한 번에 받을 최대 크기를 8G로 정합니다" width="480" />
  </picture>

- **프로그램**: 언어, 테마(밝게, 어둡게, 시스템 설정 따름), 설치, 로그인할 때 시작,
  Windows의 입력 도우미.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-program.ko-0.4.2-dark.gif" />
    <img src="docs/settings-program.ko-0.4.2.gif" alt="프로그램 탭: 언어 목록을 열어 보고, 테마를 바꿨다가 되돌립니다" width="480" />
  </picture>

- **업데이트**: 버전, 새 버전에서 바뀐 내용과 설치 버튼, 확인 주기.

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/settings-updates.ko-0.4.2-dark.gif" />
    <img src="docs/settings-updates.ko-0.4.2.gif" alt="업데이트 탭: 새 버전이 있는지 확인하고, 자동 확인을 껐다 켜고, 확인 간격 목록을 엽니다" width="480" />
  </picture>

### 설정 파일

설정은 텍스트 파일 하나에 한 줄에 `키 = 값` 하나씩 들어 있습니다(`#` 뒤는 주석).
위치는 Windows에서 `%APPDATA%\floe\floe.conf`, 그 밖에서는
`~/.config/floe/floe.conf`(`XDG_CONFIG_HOME`을 설정했다면
`$XDG_CONFIG_HOME/floe/floe.conf`)입니다. 모든 키는 생략할 수 있습니다. 모르는 키,
두 번 쓴 키, 잘못된 값은 줄 번호와 함께 알려 줍니다.

| 키 | 값 |
|---|---|
| `role` | `server` 또는 `client` |
| `secret` | 페어링 문자열 |
| `listen` | 서버에서 연결을 받을 주소와 포트. 기본값 `0.0.0.0:24900` |
| `server` | 클라이언트가 접속할 서버. `HOST` 또는 `HOST:PORT` |
| `name` | 서버가 이 클라이언트 화면을 배치할 때 쓰는 이름. 기본값은 호스트 이름 |
| `side`, `align`, `offset`, `server_monitor` | 서버에서 이름과 상관없이 클라이언트를 둘 자리. 차례로 `left`, `right`, `top`, `bottom` 중 하나 / `proportional`(기본값), `top`, `center`, `bottom` 중 하나 / 그 변을 따라 옮길 픽셀 수 / 서버 모니터 번호. 첫 모니터가 0 (설정 창에는 모니터 1 로 보임). Windows PC 두 대가 이 자리를 같이 쓰게 하지 않는다. 입력 도우미가 먼저 연결된 쪽이 자리를 갖고 다른 쪽은 거절되므로, 아래처럼 각각 이름을 적는다 |
| `client.NAME.side`, `.of`, `.align`, `.offset`, `.server_monitor` | 서버에서 이름이 NAME인 클라이언트를 둘 자리. 값은 위와 같고, `of`는 `server`(기본값)나 다른 클라이언트의 NAME |
| `split`, `client.NAME.split` | 서버에서 클라이언트 모니터 사이에 서버를 둔다. 모니터를 가로지르지 않는 선 가운데 왼쪽(`top`·`bottom`이면 위쪽)부터 N번째(1~15)에서 둘로 나눠 서버 양쪽에 하나씩 붙인다. 그 자리에서 나눌 수 없으면(모니터가 하나만 남은 때) 화면 전체를 `side` 쪽에 붙인다. `of`가 다른 클라이언트면 쓸 수 없다 |
| `language` | `en`, `ko`, `ja`, `zh-CN`, `zh-TW`, `de`, `fr`, `es` 또는 `system`(기본값) |
| `theme` | `system`(기본값), `light`, `dark` |
| `notify` | `on`(기본값) 또는 `off`. 파일 복사 알림 |
| `max_copy_size` | 상대 컴퓨터에서 받을 가장 큰 복사 크기(예: `64G`) 또는 `off`(기본값) |
| `secure_desktop` | `on`(기본값) 또는 `off`. Windows 입력 도우미 |
| `update_check` | `on`(기본값) 또는 `off`. 새 릴리스 자동 확인 |
| `update_check_every` | 확인 주기. `6h`(기본값), 또는 `1h`, `1d`, `1w`처럼 시간·일·주 단위 |
| `swap_control_command` | macOS 클라이언트에서 `on` 또는 `off`(기본값). 서버의 Ctrl 키를 Command 로, Windows 키를 Control 로 넣어 Ctrl+C, Ctrl+V 로 복사·붙여넣기 |
| `reverse_wheel` | 클라이언트에서 `on` 또는 `off`(기본값). 휠 방향을 위아래·좌우 모두 반대로 |
| `cross` | 서버에서 커서가 화면 가장자리를 넘는 방식. `free`(기본값)는 바로, `held`는 `cross_keys`를 누르고 있을 때만 넘어가고, `hotkey`는 가장자리로는 넘지 않고 `next_screen_hotkey`로만 옮긴다. `held`여도 서버로 돌아올 때는 키가 필요 없다 |
| `cross_keys` | 서버에서 `cross = held`일 때 누르고 있을 키. `ctrl`(기본값), `alt`, `shift`, `meta`(Windows 키나 Command 키), 또는 `ctrl+shift`, `ctrl+space`처럼 여러 개. 넘어가려고 누른 키는 클라이언트에 입력되지 않는다 |
| `next_screen_hotkey` | 서버에서 커서를 연결된 다음 화면 가운데로 옮기는 단축키. 마지막 화면 다음은 서버로 돌아온다. `ctrl+alt+n`처럼 쓰거나 `off`(기본값). `cross` 값과 상관없이 쓸 수 있다 |

배치 프로필은 같은 폴더의 `profiles.conf`에 들어 있습니다. `profile`은 쓰고 있는
프로필의 이름이고(없으면 `default`), `profile.NAME.KEY`는 다른 프로필의 배치
키입니다(예: `profile.집.side`, `profile.집.client.laptop.side`).

주요 키는 `floe server`와 `floe client`를 실행할 때 옵션으로도 줄 수 있습니다(목록은
`floe --help`). 페어링 문자열은 본인만 읽을 수 있는 파일에 넣어 두고
`--secret-file 파일`로 넘기세요. 파일 자리에 `-`를 쓰면 표준 입력에서 읽습니다.
`--secret` 뒤에 직접 쓴 값은 프로세스 목록에 그대로 드러나서, 같은 컴퓨터를 쓰는 다른
사용자가 볼 수도 있습니다.

## 알려진 한계

- 시스템 전체의 마우스 움직임에 훅을 거는 프로그램은 양쪽 커서를 느리게 합니다. Windows 클라이언트에서는 버튼을 누른 채 그린 선이 늦거나 모서리가
  잘릴 수 있습니다. 그 프로그램을 끄면 돌아옵니다.
- GNOME 50까지, KDE Plasma 6.7 이전의 서버에는 클립보드가 없습니다. 자기
  클립보드를 공유하지 못하고, 클라이언트에서 복사한 것을 붙여넣을 수 없습니다.
  다른 클라이언트로는 넘어갑니다.
- KDE의 Klipper는 비워진 클립보드를 되돌려 놓으므로 KDE에서는 지운 내용이
  남습니다. GNOME도 Floe가 비운 클립보드를 되돌려 놓습니다.
- macOS의 Chrome 시크릿 창에서 한 복사는 표시가 없어 보냅니다.
- wlroots 데스크톱의 서버에는 클라이언트에서 끌어 온 파일을 놓을 수 없습니다. Windows
  서버에서도 파일을 끌고 넘어올 때 관리자 권한으로 실행한 창이 앞에 있으면 놓을 수 없습니다.
- 서버가 Wayland면 `cross = held`와 `next_screen_hotkey`는 데스크톱이 허용하는 만큼만
  동작합니다. GNOME은 어떤 키가 눌려 있는지 알려 주지 않아 `held`를 쓸 수 없고, 이때
  커서는 가장자리를 넘지 않습니다. KDE Plasma에서는 Ctrl, Alt, Shift, Meta로만 됩니다.
  단축키는 GNOME 48 이상과 KDE Plasma에서 되며, 데스크톱이 허용할지 한 번 묻습니다.
  데스크톱이 이미 쓰는 조합(GNOME의 Ctrl+Alt+오른쪽 화살표 등)은 쓸 수 없습니다.
  wlroots 데스크톱에서는 커서가 클라이언트에 있을 때만 됩니다.
- Linux에서 쓰고 있는 데스크톱을 그대로 공유하면(GNOME 원격 데스크톱, KRdp,
  KRFB) 원격 세션으로 알아채지 못해 입력이 계속 넘어갑니다.

## 동작 방식

<p align="center"><img src="assets/how-it-works.ko.svg" alt="Floe 동작 방식: 서버가 마우스와 키보드 입력을 가로채 커서는 UDP로, 키는 UDP와 TCP 둘 다로, 클립보드와 파일은 TCP로 클라이언트에 보낸다" width="860" /></p>

- **페어링.** 클라이언트는 서버의 TCP 24900번 포트로 접속합니다. 두 컴퓨터는
  시크릿을 보내지 않고 같은 페어링 시크릿을 가졌는지 확인하고(CPace), 이 연결에서만
  쓸 키를 만듭니다. 그 뒤로 오가는 것은 모두 암호화합니다. 두 컴퓨터의 CPU가 모두
  AES 가속을 지원하면 더 빠른 AES-256-GCM을, 아니면 ChaCha20-Poly1305를 씁니다.
  Floe가 알아서 고르며, 어느 쪽을 쓰는지는 로그에 나옵니다.
- **서버 신원.** 서버는 처음 실행할 때 만들어 설정 옆에 둔 자기 키(`server.key`)로
  연결에 서명합니다. 클라이언트는 페어링 문자열에 적힌 서버만 받아들이므로, 시크릿을
  가진 다른 컴퓨터가 서버 행세를 할 수 없습니다. 시크릿만 든 페어링 문자열(클라이언트나
  이전 Floe가 만든 것)은 시크릿을 가진 첫 서버를 받아들이고 그 뒤로는 그 서버만
  받아들입니다(`known_servers`). 서버 키가 바뀌면 클라이언트는 연결을 멈추고
  알립니다. 페어링 문자열을 다시 붙여넣으세요.
- **커서.** 커서가 클라이언트에 있는 동안 서버는 위치를 같은 번호의 포트로 UDP로
  보냅니다. 클라이언트가 접속한 서버 주소에서 보내므로 클라이언트 방화벽은 이를
  keepalive의 응답으로 받습니다. 클라이언트는 가장 최근 위치만 씁니다. 버튼을 누른
  동안에는 함께 온 위치를 0.5ms 분량까지 같이 넣고, 패킷마다 최근 64ms의 위치(최대
  64개)를 다시 실어 패킷이 유실되어도 그린 선의 모양을 지킵니다.
  커서가 움직이는 동안 클라이언트는 1ms마다 깨어나 프로세서가 깊은 절전에 들지
  않게 합니다.
- **크기 비율.** 이동 거리는 서버 화면 대비 클라이언트 화면 크기의 비율로 맞춥니다.
  크기가 같으면 1픽셀은 1픽셀입니다.
- **키, 클립보드, 파일.** 키, 버튼, 휠, 클립보드는 TCP 연결로, 파일은 그 옆의 두
  번째 연결로 보냅니다. 키, 버튼, 휠은 UDP로도 함께 보내고, 클라이언트가 받았다고
  답할 때까지 되풀이해 보냅니다. 그래서 패킷을 잃어도 TCP가 알아채고 다시 보낼
  때까지 클릭이 늦어지지 않습니다. 클라이언트는 번호를 세어 먼저 온 쪽을 한 번만,
  보낸 순서대로 넣습니다. 한쪽이 이전 Floe이면 TCP로만 보냅니다. 버튼은 누른 자리를
  함께 실어, 커서 위치보다 먼저 도착해도 그 자리에서 눌립니다. 커서가 클라이언트에
  있는 동안 서버는 잰 링크 속도보다 조금 느리게, 짧게 나눠 파일을 보내 커서와 키가
  거의 기다리지 않게 합니다. 클라이언트에서 복사한 파일은 서버에 들어오는 대로 다른
  클라이언트로 넘어갑니다.
- **터미널에서 붙여넣기(FUSE가 있는 Linux).** 받는 중에도 클립보드에 올라옵니다.
  `wl-paste -t text/uri-list`(Wayland)나
  `xclip -selection clipboard -o -t text/uri-list`(X11)가
  `file:///run/user/<uid>/floe/stream/paste/<id>/<이름>`을 출력하고, 그 경로에서
  `cp`하면 받는 대로 복사됩니다. `cp`가 1 MiB 이상 읽은 뒤 멈추면 3초 뒤에 받기도
  취소됩니다. 이 폴더는 다 읽으면 사라지므로 Klipper 기록에 남기지 않습니다.
- **Windows 입력 도우미.** 서버에서는 관리자 권한 창이 앞에 있고 커서가
  클라이언트에 있을 때만 마우스와 키보드를 읽습니다. `cross = held`나
  `next_screen_hotkey`를 쓰면 커서가 서버에 있어도 그런 창이 앞에 있는 동안 수식키와 그
  조합에 든 키만 읽고, `cross_keys`를 누르고 있는 동안에는 마우스도 읽습니다. 그 밖에는
  그런 창이 앞에 있는 동안 커서가 모니터 가장자리에 닿은 자리만 서버에 알려, 거기서 바로
  넘어가게 합니다. 같은
  프로그램, 같은 버전의 창이 콘솔 세션에 있을 때만 넘깁니다. 그래도 이 계정으로 실행되는 프로그램은 Floe를 띄워
  자기 코드를 넣는 식으로 관리자 권한 창에 치는 입력을 읽을 수 있습니다. 클라이언트의
  도우미는 앞선 도우미가 키나 버튼을 누른 채 강제로 끝났을 때만, 그것을 뗄 때까지 그
  컴퓨터에서 누르는 입력을 봅니다. 그 키와 버튼인지만 확인하고, 저장하거나 보내지
  않습니다. 이 도우미가 멈추거나 종료돼도 입력을 잃지 않도록, 서버는 도우미가 아직 넣었다고
  답하지 않은 키와 클릭을 메모리에만 둡니다. 사용자 계정의 Floe에는 1초가 넘은 것을 넘기지
  않습니다. 넘기기 전에 무엇이 앞에 있는지 그 Floe에 묻고, 그사이 관리자 권한 창, UAC 창,
  잠금 화면이 앞에 온 적이 있으면 넘기지 않습니다. 그런 창에 친 것은 다음 도우미에게만
  넘기고, 1초쯤 안에 다음 도우미가 오지 않으면 어디에도 넣지 않습니다. 그때 연결하는
  중이면 조금 더 기다립니다. 도우미가 돌지 않는 동안 친 것은 사용자 계정의 Floe로 가므로,
  그런 창에 친 것도 일부 그리로 갈 수 있습니다. 도우미가 켜지면 그런 창에 친 것은 도우미로
  갑니다.
  도우미는 몇 개를 넣었는지만 그 Floe에 알리고, 무엇을 넣었는지는 알리지 않습니다. 도우미가
  마우스 버튼을 넣는 도중에 멈추면, 늦게 들어오는 그 버튼을 막으려고 사용자 계정의 Floe가
  도우미가 다시 움직이거나 끝날 때까지 그 컴퓨터의 마우스 입력을 봅니다. 저장하거나 보내지
  않습니다. 배포된 Floe는 Floe의 배포 서명이 있는 파일로만 도우미를 설치하고 업데이트합니다.
- **잠긴 서버.** Windows에서는 잠기는 즉시, Linux(logind에 알리는 GNOME과 KDE
  Plasma)와 macOS에서는 다음에 마우스를 움직이거나 키를 누를 때 커서가 돌아옵니다.
- **창 그리기.** Windows에서 OpenGL 2.0이 없으면(원격 데스크톱, 그래픽 드라이버가
  없는 가상 머신) wgpu와 Direct3D 12로, 드라이버가 없으면 WARP로 그립니다. 창을 열어
  둔 채 콘솔과 원격 데스크톱 사이를 오가면 창이 그대로 다시 열립니다. Linux에서는
  라이브러리가 없으면 Wayland와 X11 중 다른 쪽으로 엽니다. 어느 쪽도 안 되면 이유와
  설정 파일로 설정하는 방법을 알려 줍니다.
- **X11.** X 서버의 XInput 2와 XTEST 확장을 쓰므로 권한을 묻지 않습니다.

## 빌드

Floe는 Rust 워크스페이스입니다(Rust 2024 에디션).

```sh
make                 # build for this system: target/release/floe
make test            # run the tests
make update          # update the dependencies, and the libxkbcommon Floe carries
make release         # build, sign and publish the release (see below)
```

Mac에서는 Xcode 명령줄 도구(`xcode-select --install`)를 먼저 설치합니다.

Linux에서 `make`는 Floe에 넣을 libxkbcommon도 빌드합니다. 이 라이브러리가 없는
시스템에서 쓰는 것입니다. `python3`와 `bison`이 필요하고, 처음 한 번은 네트워크도
필요합니다. 빌드할 수 없으면 이유를 알리고 넣지 않은 채 Floe를 빌드합니다.
`make update`는 새 버전이 Linux 릴리스 컨테이너(Docker)에서 빌드되고 실행되면 그
버전으로 올립니다. 새 메이저 버전이 나온 크레이트는 올리지 않고 목록만 보여 줍니다.

Windows 프로그램은 GNU 툴체인으로 빌드합니다. Windows에서 직접 해도 되고 Linux에서
크로스 빌드해도 됩니다.

```sh
rustup target add x86_64-pc-windows-gnu    # and mingw-w64 for the linker
cargo build --release --target x86_64-pc-windows-gnu -p floe
```

`make release`는 `Cargo.toml` 버전의 태그 `vX.Y.Z`가 HEAD에 있고 push된 뒤에
릴리스를 올립니다. Docker, `gh`, `RELEASE_NOTES=<파일>`로 넘긴 릴리스 노트가
필요합니다. Windows는 Debian 12, Linux는 Debian 11 컨테이너에서 빌드하고, macOS는
CI가 그 태그로 빌드한 것을 가져옵니다. 그다음 `SHA256SUMS`(첫 줄
`# floe vX.Y.Z`)를 `RELEASE_SIGNING_KEY`(기본값 `~/floe/floe-jolla.key`)로 서명해
`SHA256SUMS.sig`를 만듭니다.

`make`로 만든 빌드는 업데이트할 때 서명을 확인하지 않습니다. Windows 입력 도우미를
설치하기 전의 서명 확인은 배포된 Floe에서만 합니다. `FLOE_LATEST`에 GitHub
latest release API 형식의 `file://` JSON(내려받기 URL도 `file://`)을 주면 새 릴리스
없이 업데이트를 시험할 수 있습니다.

## 라이선스

Apache License 2.0. [LICENSE](LICENSE)를 보세요. Linux 프로그램에는 libxkbcommon이 들어
있으며, 그 라이선스는 [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES)에 있습니다.
`floe licenses`로도 볼 수 있습니다.

---

<p align="center">Floe가 도움이 됐다면 GitHub에서 스타를 눌러 주세요. 다른 사람이 Floe를 찾는 데 도움이 됩니다.</p>
