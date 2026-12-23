<p align="center">
  <img src="assets/floe-512.png" alt="Floe のアイコン: 氷盤から別の氷盤へ飛び移るカーソル" width="200" />
</p>

<h1 align="center">Floe</h1>

<p align="center">ポーリングレートの高いマウスのために作った、低遅延でピクセル単位に正確な KVM。</p>

<p align="center"><a href="README.md">English</a> | <a href="README.ko.md">한국어</a> | 日本語 | <a href="README.zh-CN.md">简体中文</a></p>

<p align="center">
  <a href="https://github.com/jollaman999/floe/releases/latest"><img src="https://img.shields.io/github/v/release/jollaman999/floe?color=0969da" alt="Latest release" /></a>
  <a href="https://github.com/jollaman999/homebrew-floe"><img src="https://img.shields.io/badge/Homebrew-jollaman999%2Ffloe-2da44e?logo=homebrew&logoColor=white" alt="Homebrew tap" /></a>
  <a href="https://github.com/jollaman999/scoop-floe"><img src="https://img.shields.io/scoop/v/floe?bucket=https%3A%2F%2Fgithub.com%2Fjollaman999%2Fscoop-floe&label=Scoop&color=0284c7" alt="Scoop bucket" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/jollaman999/floe?color=1a7f37" alt="License" /></a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/kvm.ja-0.3.0-3-dark.gif" />
    <img src="docs/kvm.ja-0.3.0-3.gif" alt="Windows コンピューターのマウスとキーボードで、Ubuntu (GNOME) コンピューターと、その隣につないだ Mac (macOS 26) も操作します。設定ウィンドウで Mac を追加して Ubuntu の隣に置き、配置のプロファイルを切り替えて戻します。Windows でコピーしたテキストを Ubuntu と Mac に貼り付け、サーバーのキーボードで両方に入力し、画像を両方に貼り付け、ファイルを両方にドラッグして置きます。続いて Ubuntu に 2 台目のモニターをつなぐと設定ウィンドウがすぐに 2 台で描き直し、カーソルは Ubuntu の 2 台のモニターを通って Mac まで行って戻ります。設定ウィンドウで Ubuntu を分割してサーバーを 2 台のモニターの間に置き、テキスト・入力・画像・ファイルを両側のモニターと Mac でもう一度見せます" width="900" />
  </picture>
</p>

**Floe は、1 組のマウスとキーボードを複数のコンピューターで共有します。**
カーソルを画面の端の外へ動かすと隣のコンピューターへ移り、キーボードも付いて
いきます。コンピューター間でコピー＆ペーストし、ファイルをドラッグで渡せます。

毎秒 1000 回以上報告するマウスに合わせて作りました。動きは起きたその場で送り、
溜めてまとめて送ることはしません。

サーバーとクライアントは次の環境で動きます。

- Windows 10、11
- Wayland の Linux: GNOME 46 以降(Ubuntu 24.04 以降)、KDE Plasma 6.1 以降。
  クリップボードはクライアントが Plasma 6.6、サーバーが 6.7 から使えます。
  GNOME 45 では、権限ダイアログの「この選択を記憶する」のチェックを外せば
  動きます。Ubuntu 22.04 のようにそれより古い GNOME では、X11 セッション
  (「Ubuntu on Xorg」)でログインしてください。
- wlroots デスクトップ(Sway、Hyprland など)の Linux。設定は要りません。Sway で
  試し、Hyprland ではクライアントを試しました。
- Linux の X11 セッション(Xfce、Cinnamon、MATE など)。仮想 X ディスプレイで
  試しました。
- macOS（Apple シリコン、Intel）。サーバーにもクライアントにもなります。macOS 15 と
  26 で試しました。アクセシビリティの許可が必要で、サーバーでは入力監視の許可も
  必要です。

1 台のサーバーに複数のクライアントを同時につなげます。Floe は独自のプロトコルを
使うため、Synergy、Deskflow、Input Leap とは組み合わせられません。

## 何が違うか

| | Floe | Deskflow | Input Leap | Lan Mouse | Mouse Without Borders | Synergy |
|---|---|---|---|---|---|---|
| Windows | 対応 | 対応 | 対応 | 対応 | 対応 | 対応 |
| macOS | 対応 | 対応 | 対応 | 対応 | 非対応 | 対応 |
| X11 上の Linux | 対応 | 対応 | 対応 | 受信側のみ | 非対応 | 対応 |
| Wayland 上の Linux | GNOME 46+、KDE Plasma 6.1+、wlroots | GNOME 46+、KDE Plasma 6.1+ | 対応 | GNOME 45+、KDE Plasma 6.1+、wlroots | 非対応 | GNOME 46+、KDE Plasma 6.1+ |
| カーソルの遅延、1000 Hz の中央値: きれいなネットワーク / 損失 1% | 0.37 / 2.08 ms | 0.61 / 3.32 ms | 未測定 | 0.42 / 6.07 ms | 未測定 | 未測定 |
| クリップボード | テキスト、画像 | テキスト、画像 | テキスト、画像 | なし | テキスト、画像 | テキスト、画像 |
| ファイル | コピー＆ペースト、端をまたいだドラッグ | なし | ドラッグ(Windows、macOS) | なし | 1 ファイルのみ: コピー(100 MB まで)かドラッグ | Synergy 4 Plus、Max |
| 暗号化 | 常に有効。ペアリングの秘密(CPace) | TLS、デフォルトで有効 | TLS、デフォルトで有効 | DTLS、常に有効 | AES-GCM、共有のセキュリティキー | Synergy 3 Plus、Max で TLS |
| ライセンス、価格 | Apache-2.0、無料 | GPL-2.0、無料 | GPL-2.0、無料 | GPL-3.0、無料 | MIT、無料(PowerToys に含まれる) | 有料: Synergy 3 は $49 から、買い切り |

- 2026 年 12 月に、Floe 0.3.0、Deskflow 1.27.0、Input Leap 3.0.3、Lan Mouse
  0.11.0、PowerToys 0.103 と Synergy のウェブサイトを、各プロジェクトの README、
  ドキュメント、ソースで確認しました。Synergy の列は、別のバージョンを書いて
  いなければ Synergy 3 です。Input Leap のリポジトリはアーカイブ済みで、
  Synergy 4 はアーリーアクセスです。
- 遅延は下のグラフと同じ測定で、後ろの数は損失 1%・揺らぎ 2 ms のときです。
  Input Leap、Mouse Without Borders、Synergy は測っていません。
- Wayland でのクリップボード: Floe はクライアントが KDE Plasma 6.6、サーバーが
  6.7 から使え、GNOME 50 までのサーバーにはありません。Deskflow は GNOME 50
  以降か KDE Plasma 6.7.1 以降が必要で、Input Leap にはなく、Synergy 3 は
  3.7.1 から使えます。
- すべてのツールで確認できなかったため表から外したもの: 1000 Hz のマウスの
  動きを 1 つずつ送るか、クライアントのモニターをサーバーの両側に分けて置けるか。
  Floe はどちらもできます。

Deskflow、Lan Mouse とさらに詳しく比べると次のとおりです。

| | Deskflow(とそれを土台にした Synergy) | Lan Mouse | Floe |
|---|---|---|---|
| カーソルの移動 | TCP。パケットが 1 つ遅れると後ろの移動がすべて待たされる | UDP(DTLS)、移動ごとに差分(step)。失われた差分はそのまま失われる | UDP、移動ごとに新しい位置。遅れたり失われたりしたパケットが後ろを止めない |
| キー、ボタン | TCP、移動と同じ接続 | UDP、移動と同じチャネル、再送なし | TCP、専用の接続。抜けたり二重に入ったりしない |
| 暗号化 | TLS、デフォルトで有効 | DTLS、常に有効。送信側は受信側を確認しない | 常に有効。ペアリングの秘密(CPace)とサーバーの鍵 |
| クリップボード | テキスト、HTML、画像。Wayland ではポータルが許可したときのテキストと画像のみ | なし | テキスト、HTML、画像、双方向 |
| コピーしたパスワード | 対応なし | なし | 秘密の印が付いていれば送らない |
| ファイル | Deskflow にはない。Synergy 4(有料プラン) | なし | コピー＆ペースト、端をまたいだドラッグ |
| Wayland 上の Linux | GNOME 46+、KDE Plasma 6.1+。wlroots ではサーバーなし | GNOME 45+、KDE Plasma 6.1+、wlroots | GNOME 45+、KDE Plasma 6.1+、wlroots、サーバーとクライアント |
| X11 上の Linux | サーバーとクライアント | 受信側のみ | サーバーとクライアント |
| 画面の配置 | 画面同士が互いを囲む形 | クライアントごとに左、右、上、下 | 実際の机のとおりにドラッグ(ずれやサイズ違いもそのまま)。クライアント同士も隣に置ける |
| ライセンス | GPL-2.0(Synergy: 商用) | GPL-3.0 | Apache-2.0 |

2026 年 12 月に Deskflow v1.27.0、Lan Mouse v0.11.0 のソースで確認しました。
Synergy は Deskflow の商用ビルドです。

### カーソルの遅延

<p align="center"><img src="docs/latency-windows.svg" alt="Windows 11 サーバーから Ubuntu 26.04 GNOME クライアントへの Floe、Deskflow、Lan Mouse のカーソルの遅延。1000 Hz と 125 Hz のマウス、きれいなネットワーク、損失 1% と揺らぎ 2 ms" width="860" /></p>

Windows 11 のサーバーから、2.5 Gbit の有線 LAN にある Ubuntu 26.04 GNOME
(Wayland)のクライアントまでを測りました。1000 Hz、きれいなネットワークでは
3 つの中央値の差は 0.3 ms 以内です。125 Hz と、損失 1%・揺らぎ 2 ms では、
中央値と 99 パーセンタイルのどちらも Floe が最も低くなります。

## 主な機能

- 画面の端を越えて行き来します。サーバーで Scroll Lock を押すと、カーソルが
  すぐ戻ります(Mac では F14)。
- 画面を机の上の置き方どおりに配置します。高さ、サイズ、横のずれが違っても
  構いません。カーソルは端がつながる位置で移ります。
- 複数のクライアントを同時に使えます。サーバーの隣にも、別のクライアントの隣にも
  置けます。
- モニターが複数あるクライアントを、サーバーの両側に分けて置けます。机の配置の
  とおり、左のモニターはサーバーの左に、右のモニターはサーバーの右に置きます。
- 物理キーをそのまま送るので、各コンピューターは自分のキーボード配列で入力します。
  韓国語のハン/ヨンキーとハンジャキーも使えます。Mac のクライアントでは、ハン/ヨン
  キーで韓国語の入力ソース(システム設定 > キーボード > 入力ソースで追加)と英字の
  入力ソースを切り替え、ハンジャキーで Option-Return と同じく漢字の候補を出します。
- クリップボード: テキスト、HTML、画像を双方向でやり取りします。パスワード
  マネージャーが秘密の印を付けたパスワード(KeePassXC、Bitwarden のデスクトップ版、
  Chrome・Firefox のパスワードマネージャー)と、Chrome・Firefox のシークレット
  ウィンドウでのコピーは送りません。コピーした側がクリップボードを空にすると、
  相手側も空にします。
- ファイルとフォルダー: ファイルマネージャー間でコピー＆ペーストするか、端を
  越えてドラッグします。どの 2 台の間でも使えます。受信側の空き容量まで送れ、
  SHA-256 で検証します。
- サーバーがロックされている間、カーソルはサーバーに留まります。
- リモートセッション(リモートデスクトップ、xrdp、SSH の X 転送、macOS の画面共有)で
  使われている間は止まり、通知で一度知らせます。
- 接続が切れると、押されていたキーとボタンを放し、クライアントが再接続します。
- 設定ウィンドウとトレイアイコンは 8 言語、ライトとダークに対応します。変更は
  すぐ反映されます。

## クイックスタート

1. [最新のリリース](https://github.com/jollaman999/floe/releases/latest)から、各
   コンピューター用のプログラムをダウンロードします。

   | システム | ファイル |
   |---|---|
   | Windows 10 と 11 (x86_64) | `floe-windows-x86_64.exe` |
   | Linux x86_64 (glibc 2.31 以降) | `floe-linux-x86_64` |
   | Windows 11 on Arm (ARM64) | `floe-windows-aarch64.exe` |
   | Linux ARM64 (glibc 2.31 以降) | `floe-linux-aarch64` |
   | Apple シリコンの macOS | `floe-macos-aarch64.app.zip`(Floe.app) |
   | Intel の macOS | `floe-macos-x86_64.app.zip`(Floe.app) |
   | Ubuntu、Debian (x86_64) | `floe_X.Y.Z_amd64.deb` |
   | RHEL 9 以降、Rocky Linux 9 以降、Fedora、openSUSE (x86_64) | `floe-X.Y.Z-1.x86_64.rpm` |
   | Ubuntu、Debian (ARM64) | `floe_X.Y.Z_arm64.deb` |
   | RHEL 9 以降、Rocky Linux 9 以降、Fedora、openSUSE (ARM64) | `floe-X.Y.Z-1.aarch64.rpm` |

   すべてのコンピューターで同じバージョンを使ってください。リリースの
   `SHA256SUMS` にチェックサムがあります。

   Linux の最小構成のデスクトップで `floe-linux-x86_64` (または `floe-linux-aarch64`) のウィンドウが開かない
   ときは、X11・Wayland のライブラリを入れてください。例: Ubuntu では
   `sudo apt install libxkbcommon-x11-0`。`.deb` と `.rpm` は一緒に入れます。

   パッケージマネージャーでも入れられます。その場合は、以下のファイル名の代わりに
   `floe` を実行します。

   | システム | コマンド |
   |---|---|
   | macOS、Linux x86_64 と ARM64 ([Homebrew](https://brew.sh)) | `brew install jollaman999/floe/floe` |
   | Windows ([Scoop](https://scoop.sh)) | `scoop bucket add floe https://github.com/jollaman999/scoop-floe` のあと `scoop install floe` |
   | Ubuntu、Debian (上の `.deb`) | `sudo apt install ./floe_X.Y.Z_amd64.deb` |
   | RHEL 9 以降、Rocky Linux 9 以降、Fedora (上の `.rpm`) | `sudo dnf install ./floe-X.Y.Z-1.x86_64.rpm` |
   | openSUSE (上の `.rpm`) | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.x86_64.rpm` |
   | ARM64 の Ubuntu、Debian | `sudo apt install ./floe_X.Y.Z_arm64.deb` |
   | ARM64 の RHEL 9 以降、Rocky Linux 9 以降、Fedora | `sudo dnf install ./floe-X.Y.Z-1.aarch64.rpm` |
   | ARM64 の openSUSE | `sudo zypper install --allow-unsigned-rpm ./floe-X.Y.Z-1.aarch64.rpm` |

2. 実行します。

   - Windows: `.exe` ファイルをダブルクリックします。
   - Linux: 実行権限を付けてターミナルから実行します(ファイルマネージャーで
     ダブルクリックしても実行されないことがあります)。

     ```sh
     chmod +x floe-linux-x86_64
     ./floe-linux-x86_64
     ```

   - macOS: いちばん簡単なのは [Homebrew](https://brew.sh) です。

     ```sh
     brew install jollaman999/floe/floe
     floe
     ```

     Homebrew を使わない場合は、Floe.app を展開し、ブラウザーが付けた隔離属性を
     外してから、ターミナルで実行します。

     ```sh
     ditto -x -k floe-macos-aarch64.app.zip .
     xattr -dr com.apple.quarantine Floe.app
     ./Floe.app/Contents/MacOS/floe
     ```

     - Floe は署名していますが、Apple の公証は受けていません(公証には Apple
       Developer ID が必要です)。そのため隔離属性があると、ダブルクリックでも
       macOS は起動しません。Homebrew は隔離属性を付けません。
     - Intel の Mac ではファイル名が `floe-macos-x86_64.app.zip` です。
     - Safari がすでに展開していれば、`xattr` の行から始めます。
     - `curl` で取得したファイルには隔離属性がありません。`No such xattr` は
       無視してかまいません。

3. 設定ウィンドウが開きます。

   - **このコンピューター**で、マウスのあるコンピューターでは**サーバー**を、
     ほかでは**クライアント**を選びます。
   - **ペアリング**: サーバーで**新規作成**と**コピー**を押し、各クライアントに
     貼り付けます。
   - サーバーの**画面の配置**: 各クライアントのボックスを、カーソルが出ていく
     端の隣へドラッグします。
   - クライアントの**接続**: サーバーのアドレスと、この画面の名前を入力します
     (空欄ならホスト名)。

   変更はすぐに保存され、反映されます。必要な値がそろうと、Floe はトレイアイコンと
   ともに起動します。

4. **インストール**の**インストール**ボタンを押します。Floe が決まった場所に
   コピーされてすぐ起動し、以後はログインのたびに起動します(**ログイン時に起動**で
   オフにできます)。システムによっては、さらに次を尋ねます。

   - Windows のサーバー: UAC でファイアウォールの許可を一度、入力ヘルパーの
     インストールを一度尋ねます。ヘルパーがあると、管理者として動くウィンドウが
     前面にあってもカーソルがクライアントへ移ります。
   - Windows のクライアント: UAC で入力ヘルパーのインストールを一度尋ねます。
     ヘルパーは、サーバーのマウスとキーボードをロック画面や UAC、管理者として動く
     ウィンドウにも届かせます。拒否しても Floe は動き、あとから設定画面で
     インストールできます。
   - macOS: システム設定 > プライバシーとセキュリティ > アクセシビリティで Floe を
     許可します。サーバーでは入力監視も許可します。macOS 15 以降では、ローカル
     ネットワーク上のデバイスを探すことを許可するか聞かれたら許可します（プライバシーと
     セキュリティ > ローカルネットワーク）。許可しないと Floe は接続できません。
   - ファイアウォールが有効な macOS のサーバー: Floe を許可するため、管理者
     パスワードを一度尋ねます。

   ターミナルからは `floe install server` または `floe install client` で同じことが
   できます(`floe` はダウンロードしたファイルの名前に置き換えます)。

   設定ウィンドウをもう一度開くには、トレイアイコンをクリックします(GNOME では
   ダブルクリック、または中ボタン。macOS ではメニューバーのアイコンのメニューから
   「Floe 設定」)。トレイメニューの「Floe について」では、バージョン、現在の状態と
   レートを確認でき、アップデートも受け取れます。

   <details>
   <summary>詳細</summary>

   **Windows のサーバー: ファイアウォール**

   - 規則「Floe server (TCP)」と「Floe server (UDP)」で、サーバーのポート(変えて
     いなければ 24900)の TCP と UDP を、プライベート、ドメイン、パブリックの
     すべてのネットワークで許可します。
   - サーバーは起動のたびに、これらの規則があり、有効で、そのポートを許可し、
     サーバーとして動くプログラムを指していること、そのプログラムをブロックする規則が
     ないことを確認します(Windows 自身の「アクセスを許可する」画面をキャンセルすると、
     Windows がブロックする規則を作ります)。合わなければ(クライアントをサーバーに
     切り替えた、ポートを変えた、規則が削除された、アップデートで Floe が別の
     フォルダーに移った)UAC でまた尋ね、承認すると規則を作り直し、ブロックする規則を
     削除します。
   - 断ると規則なしで動き、次の起動時(次のログインや Floe の再起動)にまた尋ねます。

   **Windows のクライアント: 入力ヘルパー**

   - 同じ承認で、カーソルの動きを受け取るファイアウォール規則「Floe input helper (UDP)」と
     「Floe (UDP)」を加えます。これがないと Windows は何も言わずに破棄します。
     ヘルパーをオフにすると規則も削除します。
   - 拒否すると、設定画面の**ロック画面と UAC でも操作**の下に理由と、あとから
     インストールするボタンが出ます。
   - ヘルパーなしで使うなら、そのチェックを外すか、設定ファイルに
     `secure_desktop = off` と書きます。

   **Windows のサーバー: 入力ヘルパー**

   - 設定画面のチェックは**管理者として実行中のウィンドウが前面にあるときも操作**です。
   - サーバー自身の UAC とロック画面、サインイン画面は、これまでどおりサーバーの
     マウスとキーボードで操作できます。
   - Floe を更新したあと、設定画面がヘルパーのバージョンが違うと示したら、ヘルパーも
     更新してください。そうしないと、そうしたウィンドウが前面にあるとき、カーソルが
     また境界で止まります。

   **macOS**

   - Floe は `~/Applications/Floe.app` に置かれ(Homebrew で入れた場合は Homebrew が
     置いた場所)、ログイン時に LaunchAgent から起動します。
   - 許可されるまで Floe は待ちます。許可されると自動で再起動し、メニューバーに
     アイコンが現れます。
   - Floe.app は通知の許可も一度だけ尋ねます。許可すると、受信中のコピーの通知に
     キャンセルボタンが付きます。Homebrew で入れた Floe はアプリバンドルではない
     ので、このボタンは付きません。
   - サーバーのファイアウォール: システム設定 > ネットワーク > ファイアウォール >
     オプションの許可リストに Floe を加えます。サーバーは起動のたびに、
     ファイアウォールが有効なら Floe を許可しているかを確認します。許可していなければ
     (クライアントをサーバーに切り替えた、あとからファイアウォールを有効にした、
     リストから Floe が削除されたかブロックに変わった(macOS 自身の「受信接続を許可」
     画面で拒否するとこうなります)、アップデートで Floe が別のフォルダーに移った)
     管理者パスワードをまた尋ねます。断ると許可なしで動き、次の起動時(次のログインや
     Floe の再起動)にまた尋ねます。そこで**外部からの接続をすべてブロック**がオンだと
     尋ねず、クライアントは接続できません。オフにしてください。
   - アンインストール: `~/Applications/Floe.app/Contents/MacOS/floe uninstall`。
     Homebrew で入れた場合は `floe uninstall` のあと `brew uninstall floe`。
     ファイアウォールの許可リストの Floe は残るので、そこで削除してください。

   **ターミナル**

   - macOS では `./Floe.app/Contents/MacOS/floe install client`。
   - Windows PowerShell 5.1 では、Floe がコンソールプログラムではないため
     `> out.txt` では出力を保存できません。`| Out-File out.txt` を使うか、cmd で
     実行してください。

   </details>

Linux の GNOME・KDE Plasma(Wayland)では、デスクトップがサーバーでは入力キャプチャの
許可を、クライアントではリモート操作の許可を求めます。許可してください。ファイルを
サーバーにドロップするには、サーバーが続けて求めるリモート操作の許可も出します。
X11 セッションでは何も尋ねられません。

<details>
<summary>詳細</summary>

- GNOME 46 では、サーバーは起動のたびに尋ねられ、自分のクリップボードは共有
  しません。GNOME 46 の入力キャプチャのポータルが、どちらにも対応していません。
- KDE Plasma では、そのダイアログの「without asking next time」にチェックを
  入れてください。GNOME・KDE Plasma のクライアントは一度だけ尋ね、答えを
  記憶します。
- サーバーのリモート操作の許可は一度だけ求められます。許可すると、クライアント
  からドラッグしてきたファイルをサーバーにドロップできます。KDE Plasma の
  サーバーは、ファイルをクライアントへドラッグしたあと Escape を押して、サーバー側の
  ドラッグも終わらせます。許可しなくても、ほかの機能はそのまま使えます。
- そのサーバーで FUSE を使えないと(fuse3 が入っていない、コンテナーのように
  /dev/fuse がないなど)、大きなフォルダーのようにまだ届ききっていないファイルは、
  Dolphin などの KDE のアプリにはドロップされません。KDE のアプリは 1 秒までしか
  待ちません。GNOME のアプリは届くまで待ちます。
- GNOME のサーバーでは、ファイルをクライアントへドラッグしたあと、サーバーに
  戻って最初のクリックはそのドラッグを終わらせるだけになります。

</details>

## アップデート

サーバーとクライアントをすべて同じバージョンにしてください。バージョンが違うと
接続できないことがあります。どちらが古いかは「Floe について」ウィンドウ、設定
ウィンドウ、トレイメニュー、通知で知らせます。

- トレイメニューの**Floe について**と設定ウィンドウの**インストール**で、バージョンを
  表示し、新しいリリースを確認して**アップデート**でインストールします。インストール
  するのは署名が正しいリリースだけです。
- 実行中の Floe も 6 時間ごとに確認し、直近 1 時間に確認していなければ起動して
  まもなくも確認します。新しいバージョンが出ると、**アップデート**ボタン付きの通知を
  出し、トレイメニューに**Floe X.Y.Z にアップデート**を加えます。**インストール**の
  **アップデートを自動で確認**で、オフにしたり間隔(1 時間、6 時間、12 時間、1 日、
  1 週間)を変えたりできます。
- 新しい Floe をダウンロードして開くと、先に尋ねます。**アップデート**は
  インストール済みの Floe(オンにしてある入力ヘルパーも)を置き換えて起動し直します。
  **今回だけ実行**はインストール済みのものをそのままにします。
- Windows では、入力ヘルパーも Floe と一緒に UAC 一回でアップデートします。
  ヘルパーだけが古いままだと、通知でアップデートを勧めます。
- `.deb` や `.rpm` で入れた Floe も自分でアップデートします。新しいリリースの
  パッケージをダウンロードし、管理者パスワードを尋ねてから(pkexec)`apt-get`、
  `dnf`、`zypper` でインストールします。pkexec がない、パスワード入力をキャンセル
  した、インストールに失敗した場合は、ダウンロードしたパッケージを手動で入れる
  コマンドを示します。
- Homebrew、Scoop、winget、AUR で入れた Floe は自分ではアップデートせず、通知で
  コマンド(`brew upgrade floe`、`scoop update floe`、`yay -Syu floe-kvm-bin` など)を
  示します。
- macOS で以前のバージョンが `~/.local/bin/floe` に入れた Floe は、新しいバージョンが
  最初に起動したときに `~/Applications/Floe.app` へ移ります。このときアクセシビリティ
  (サーバーでは入力監視も)と通知の許可をもう一度求められることがあります。

## 設定

`floe settings`、または引数なしの `floe` で設定ウィンドウが開きます。トレイ
メニューからも開けます。保存するとすぐ反映されます。

- **このコンピューター**: サーバーかクライアントか、**テーマ**(ライト、ダーク、
  システムに合わせる)。
- ペアリングの秘密とアドレス。サーバーもクライアントも、そのポートで TCP と UDP を
  使います。サーバーでは受信を、クライアントでは送信を許可してください。
- サーバーの**画面の配置**: サーバーのモニターが 1 台ずつ表示され、クライアントをそ
  の周りや別のクライアントの隣へドラッグします。一度つないだクライアントは実際のモニ
  ターの形で描かれ、モニターごとに番号と解像度が出ます。いまつながっていないクライア
  ントは最後に見たモニターの形で薄く描かれ、「未接続」と出ます。クライアントを右クリ
  ックすると、そのモニターを二つに分けてサーバーの両側(左右か上下のうち、モニターを
  分けられる向き)に一つずつ置く(配置の下の**分割**と同じです)、名前を変える、接する
  側や隣のモニターを変える、削除する、ができます。このコンピューターのモニターや何も
  ない所を右クリックすると、そこにクライアントを追加します。
- 配置のプロファイル: 画面の配置カードの右上の一覧で選ぶと、サーバーはすぐその
  配置を使います。**追加**は表示中の配置から新しく作り、鉛筆のボタンは名前を変え、
  **削除**は消します(最後の 1 つは残ります)。20 個まで作れます。
- **インストール**: インストール、ログイン時の起動、アップデートを確認する間隔、
  バージョンと、新しいバージョンが出たときの**アップデート**ボタン。

### 設定ファイル

設定は 1 つのテキストファイルに、1 行 1 つの `キー = 値` で入っています(`#`
以降はコメント)。場所は Windows では `%APPDATA%\floe\floe.conf`、それ以外では
`~/.config/floe/floe.conf`(`XDG_CONFIG_HOME` を設定していれば
`$XDG_CONFIG_HOME/floe/floe.conf`)です。どのキーも省略できます。未知のキー、
2 回書いたキー、正しくない値は、行番号とともに知らせます。

| キー | 値 |
|---|---|
| `role` | `server` または `client` |
| `secret` | ペアリング文字列 |
| `listen` | サーバーで接続を受けるアドレスとポート。既定は `0.0.0.0:24900` |
| `server` | クライアントが接続するサーバー。`HOST` または `HOST:PORT` |
| `name` | サーバーがこのクライアントの画面を配置するときに使う名前。既定はホスト名 |
| `side`、`align`、`offset`、`server_monitor` | サーバーで、名前にかかわらずクライアントを置く位置。順に `left`、`right`、`top`、`bottom` のいずれか / `proportional`(既定)、`top`、`center`、`bottom` のいずれか / その辺に沿ってずらすピクセル数 / サーバーのモニター番号。最初のモニターが 0(設定ウィンドウではモニター 1 と表示) |
| `client.NAME.side`、`.of`、`.align`、`.offset`、`.server_monitor` | サーバーで、名前が NAME のクライアントを置く位置。値は上と同じで、`of` は `server`(既定)かほかのクライアントの NAME |
| `split`、`client.NAME.split` | サーバーで、クライアントのモニターの間にサーバーを置く。モニターをまたがない線のうち左(`top`・`bottom` なら上)から N 番目(1~15)で二つに分け、サーバーの両側に一つずつ置く。そこで分けられないとき(モニターが一つだけのとき)は画面全体を `side` 側に置く。`of` がほかのクライアントのときは使えない |
| `language` | `en`、`ko`、`ja`、`zh-CN`、`zh-TW`、`de`、`fr`、`es`、または `system`(既定) |
| `theme` | `system`(既定)、`light`、`dark` |
| `notify` | `on`(既定)または `off`。ファイルのコピーの通知 |
| `max_copy_size` | ほかのコンピューターから受け取る最大のコピーサイズ(例: `64G`)、または `off`(既定) |
| `secure_desktop` | `on`(既定)または `off`。Windows の入力ヘルパー |
| `update_check` | `on`(既定)または `off`。新しいリリースの自動確認 |
| `update_check_every` | 確認の間隔。`6h`(既定)、または `1h`、`1d`、`1w` のような時間・日・週の単位 |
| `swap_control_command` | macOS のクライアントで `on` または `off`(既定)。サーバーの Ctrl キーを Command、Windows キーを Control として送り、Ctrl+C と Ctrl+V でコピーと貼り付け |
| `reverse_wheel` | クライアントで `on` または `off`(既定)。ホイールの向きを上下も左右も逆に |

配置のプロファイルは、同じフォルダーの `profiles.conf` に入っています。`profile` は
使用中のプロファイルの名前(ない場合は `default`)、`profile.NAME.KEY` はほかの
プロファイルの配置のキーです(例: `profile.Home.side`、
`profile.Home.client.laptop.side`)。

## 既知の制限

- システム全体のマウスの動きにフックをかけるプログラムは、どちら側でも
  カーソルを遅くします。Windows クライアントでは、ボタンを押したまま
  描いた線が遅れたり角が欠けたりすることがあります。そのプログラムを閉じれば
  戻ります。
- GNOME 50 まで、KDE Plasma 6.7 より前のサーバーにはクリップボードがありません。
  自分のクリップボードを共有できず、クライアントでコピーしたものを貼り付けられ
  ません。ほかのクライアントには渡ります。
- KDE の Klipper は空になったクリップボードを元に戻すので、KDE では消した内容が
  残ります。GNOME も Floe が空にしたクリップボードを元に戻します。
- macOS の Chrome のシークレットウィンドウでのコピーは印が付かないので、送られます。
- wlroots デスクトップのサーバーには、クライアントからドラッグしたファイルを
  ドロップできません。
- Linux で使用中のデスクトップをそのまま共有する場合(GNOME リモートデスクトップ、
  KRdp、KRFB)は、リモートセッションとして検出できず、共有中も入力が渡ります。

## 仕組み

<p align="center"><img src="assets/how-it-works.ja.svg" alt="Floe の動作: サーバーがマウスとキーボードを捕捉し、カーソルを UDP で、キー・クリップボード・ファイルを TCP でクライアントへ送る" width="860" /></p>

- **ペアリング。** クライアントは TCP のポート 24900 でサーバーに接続します。両者は
  秘密を送らずに、同じペアリングの秘密を持っていることを証明し(CPace)、この接続だけで
  使う鍵を作ります。キー入力とカーソルの移動は ChaCha20-Poly1305 で暗号化します。
- **サーバーの身元。** サーバーは初回の実行時に作って設定の隣に置いた自分の鍵
  (`server.key`)で接続に署名します。クライアントはペアリング文字列が示すサーバー
  だけを受け入れるので、秘密を持つほかのコンピューターはサーバーになりすませません。
  秘密だけのペアリング文字列(クライアントや以前の Floe が作ったもの)は、秘密を持つ
  最初のサーバーを受け入れ、以後はそのサーバーだけを受け入れます(`known_servers`)。
  サーバーの鍵が変わると、クライアントは接続をやめて知らせます。ペアリング文字列を
  貼り直してください。
- **カーソル。** カーソルがクライアントにある間、サーバーは同じ番号のポートへ UDP で
  位置を送ります。クライアントが接続したサーバーのアドレスから送るので、クライアントの
  ファイアウォールはこれを keepalive への応答として受け入れます。クライアントは最新の
  位置だけを使います。ボタンを押している間は、一緒に届いた位置も 0.5 ms 分まで入れ、
  描いた線の形を保ちます。カーソルが動いている間、クライアントは 1 ms ごとに起き、
  プロセッサーが深い省電力状態に入らないようにします。
- **大きさの比。** 移動量はサーバーの画面に対するクライアントの画面の大きさの比で
  変えます。同じ大きさなら 1 ピクセルは 1 ピクセルです。
- **キー、クリップボード、ファイル。** キー、ボタン、ホイール、クリップボードは TCP
  接続で、ファイルはその隣の 2 本目の接続で送ります。カーソルがクライアントにある間、
  サーバーは測った回線速度の 4 分の 3 でファイルを送り、カーソルとキーを待たせません。
  クライアントでコピーしたファイルは、サーバーに届くそばからほかのクライアントへ
  渡ります。
- **ターミナルで貼り付け(FUSE がある Linux)。** 受信中からクリップボードに載ります。
  `wl-paste -t text/uri-list`(Wayland)か
  `xclip -selection clipboard -o -t text/uri-list`(X11)が
  `file:///run/user/<uid>/floe/stream/paste/<id>/<名前>` を出力し、そのパスから `cp`
  すると届いた分から順にコピーされます。`cp` が 1 MiB 以上読んだあとで止まると、3 秒後に
  受信も取り消されます。このフォルダーは読み終わると消えるので、Klipper の履歴には
  残しません。
- **Windows の入力ヘルパー。** サーバーでは、管理者として動くウィンドウが前面にあり、
  カーソルがクライアントにあるときだけマウスとキーボードを読みます。渡すのは同じ
  プログラム・同じバージョンのウィンドウで、コンソールのセッションにあるものだけです。
  それでも、このアカウントで動くプログラムは Floe を起動して自分のコードを入れることで、
  管理者として動くウィンドウに打った入力を読めます。
- **サーバーのロック。** Windows ではロックした瞬間に、Linux(logind に知らせる GNOME と
  KDE Plasma)と macOS ではサーバーで次にマウスを動かすかキーを押したときに、カーソルが
  戻ります。
- **ウィンドウの描画。** Windows で OpenGL 2.0 がない環境(リモートデスクトップ、
  グラフィックドライバーのない仮想マシン)では wgpu と Direct3D 12 で、ドライバーが
  なければ WARP で描画します。ウィンドウを開いたままコンソールとリモートデスクトップを
  行き来すると、そのまま開き直します。Linux ではライブラリがないと、Wayland と X11 の
  もう一方で開きます。どれもだめなときは、理由と設定ファイルでの設定方法を知らせます。
- **X11。** X サーバーの XInput 2 と XTEST 拡張を使うので、許可は求められません。

## ビルド

Floe は Rust のワークスペースです(Rust 2024 エディション)。

```sh
make                 # build for this system: target/release/floe
make test            # run the tests
make update          # update the dependencies
make release         # build, sign and publish the release (see below)
```

Mac では、先に Xcode コマンドラインツール(`xcode-select --install`)を入れます。

Windows のプログラムは GNU ツールチェーンでビルドします。Windows 上でも、Linux からの
クロスビルドでもかまいません。

```sh
rustup target add x86_64-pc-windows-gnu    # and mingw-w64 for the linker
cargo build --release --target x86_64-pc-windows-gnu -p floe
```

`make release` は、`Cargo.toml` のバージョンのタグ `vX.Y.Z` が HEAD にあり push
済みになってからリリースを公開します。Docker、`gh`、`RELEASE_NOTES=<ファイル>` で
渡すリリースノートが必要です。Windows 版は Debian 12、Linux 版は Debian 11 の
コンテナでビルドし、macOS 版は CI がそのタグでビルドしたものを取り込みます。そのうえで
`SHA256SUMS`(1 行目は `# floe vX.Y.Z`)を `RELEASE_SIGNING_KEY`(既定は
`~/floe/floe-jolla.key`)で署名し、`SHA256SUMS.sig` を作ります。

`make` で作ったビルドは、アップデート時に署名を確認しません。`FLOE_LATEST` に
GitHub の latest release API と同じ形式の `file://` の JSON(ダウンロード URL も
`file://`)を指定すると、新しいリリースなしでアップデートを試せます。

## ライセンス

Apache License 2.0。[LICENSE](LICENSE) を参照してください。

---

<p align="center">Floe が役に立ったら、GitHub でスターを付けてください。ほかの人が Floe を見つけやすくなります。</p>
