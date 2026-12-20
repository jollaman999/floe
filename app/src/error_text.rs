//! The errors the settings and info windows show, in each language. The
//! English of a settings error is what the command line says of it; what
//! the system or a parser said is kept as it said it, after the words of
//! the window's language.

use server::layout::PlanError;

use crate::config::Error;
use crate::i18n::Lang;

/// The texts, each in [`Lang::ALL`] order. `{a}` and `{b}` are filled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum E {
    WeakSecret,
    NotASize,
    ZeroSize,
    SizeTooLarge,
    NotAddress,
    NotNumber,
    BadSide,
    BadAlign,
    NotHostPort,
    BadRole,
    BadLanguage,
    BadNotify,
    ClientMonitor,
    UnknownKey,
    BadName,
    ServerName,
    NoEquals,
    SetTwice,
    NoValue,
    Line,
    Key,
    File,
    Read,
    Write,
    KeyFile,
    NoKeyFolder,
    OtherKey,
    OrIn,
    NoSecret,
    NoSide,
    NeedsSide,
    NoClientSide,
    OffsetNeedsAlign,
    PlanEmpty,
    PlanEmptyName,
    PlanTwice,
    PlanUnnamedOf,
    PlanClient,
    PlanMonitorOf,
    PlanNotPlaced,
    PlanNoWayBack,
    Unnamed,
    ServerRequired,
    NotAPort,
    NoScreen,
    Layout,
    NoFolder,
    NoRandom,
    HelperNotWindows,
    HelperNoProgram,
    HelperCannotAsk,
    HelperNotStarted,
    HelperNoFolder,
    InstallFailed,
    UninstallFailed,
    AutostartFailed,
    CheckFailed,
    UpdateFailed,
    CannotConnect,
    ClientNameBad,
    ClientNameLong,
}

impl E {
    #[cfg(test)]
    const ALL: [E; 61] = [
        E::WeakSecret,
        E::NotASize,
        E::ZeroSize,
        E::SizeTooLarge,
        E::NotAddress,
        E::NotNumber,
        E::BadSide,
        E::BadAlign,
        E::NotHostPort,
        E::BadRole,
        E::BadLanguage,
        E::BadNotify,
        E::ClientMonitor,
        E::UnknownKey,
        E::BadName,
        E::ServerName,
        E::NoEquals,
        E::SetTwice,
        E::NoValue,
        E::Line,
        E::Key,
        E::File,
        E::Read,
        E::Write,
        E::KeyFile,
        E::NoKeyFolder,
        E::OtherKey,
        E::OrIn,
        E::NoSecret,
        E::NoSide,
        E::NeedsSide,
        E::NoClientSide,
        E::OffsetNeedsAlign,
        E::PlanEmpty,
        E::PlanEmptyName,
        E::PlanTwice,
        E::PlanUnnamedOf,
        E::PlanClient,
        E::PlanMonitorOf,
        E::PlanNotPlaced,
        E::PlanNoWayBack,
        E::Unnamed,
        E::ServerRequired,
        E::NotAPort,
        E::NoScreen,
        E::Layout,
        E::NoFolder,
        E::NoRandom,
        E::HelperNotWindows,
        E::HelperNoProgram,
        E::HelperCannotAsk,
        E::HelperNotStarted,
        E::HelperNoFolder,
        E::InstallFailed,
        E::UninstallFailed,
        E::AutostartFailed,
        E::CheckFailed,
        E::UpdateFailed,
        E::CannotConnect,
        E::ClientNameBad,
        E::ClientNameLong,
    ];

    fn all(self) -> [&'static str; 8] {
        match self {
            E::WeakSecret => [
                "not a secret made by `floe pair`: on the server run `floe pair --save` \
                 or press New in the settings window, and paste the new one on each client \
                 (a secret a person made up can be guessed from a recorded connection)",
                "`floe pair` 로 만든 비밀이 아닙니다. 서버에서 `floe pair --save` 를 실행하거나 \
                 설정 창에서 새로 만들기를 누른 뒤, 새 비밀을 각 클라이언트에 붙여 넣으세요\
                 (사람이 지은 비밀은 기록해 둔 통신에서 알아낼 수 있습니다)",
                "`floe pair` で作ったシークレットではありません。サーバーで `floe pair --save` \
                 を実行するか設定ウィンドウで新規作成を押し、新しいシークレットを各クライアントに\
                 貼り付けてください(人が考えたシークレットは、記録された通信から推測されるおそれがあります)",
                "不是用 `floe pair` 生成的密钥：请在服务器上运行 `floe pair --save` 或在设置窗口中\
                 点新建，再把新密钥粘贴到每台客户端(人为编造的密钥可能从录下的连接中被猜出)",
                "不是用 `floe pair` 產生的密鑰：請在伺服器上執行 `floe pair --save` 或在設定視窗中\
                 按新建，再把新密鑰貼到每台用戶端(人為編造的密鑰可能從錄下的連線中被猜出)",
                "kein mit `floe pair` erzeugtes Geheimnis: auf dem Server `floe pair --save` \
                 ausführen oder im Einstellungsfenster Neu drücken und das neue auf jedem Client \
                 einfügen (ein ausgedachtes Geheimnis lässt sich aus einer mitgeschnittenen \
                 Verbindung erraten)",
                "ce secret n'a pas été créé par `floe pair` : sur le serveur, lancez \
                 `floe pair --save` ou appuyez sur Nouveau dans la fenêtre des réglages, puis \
                 collez le nouveau sur chaque client (un secret inventé peut être deviné à partir \
                 d'une connexion enregistrée)",
                "no es un secreto creado con `floe pair`: en el servidor ejecute \
                 `floe pair --save` o pulse Nuevo en la ventana de ajustes, y pegue el nuevo en \
                 cada cliente (un secreto inventado se puede adivinar a partir de una conexión \
                 grabada)",
            ],
            E::NotASize => [
                "{a} is not a size such as 64G, or off",
                "64G 같은 크기나 off 로 써야 합니다: {a}",
                "64G のようなサイズか off で指定してください: {a}",
                "{a} 不是 64G 这样的大小，也不是 off",
                "{a} 不是 64G 這樣的大小，也不是 off",
                "{a} ist keine Größe wie 64G und nicht off",
                "{a} n'est ni une taille comme 64G, ni off",
                "{a} no es un tamaño como 64G ni off",
            ],
            E::ZeroSize => [
                "0 takes nothing; use off for no limit",
                "0 이면 아무것도 받지 않습니다. 제한을 없애려면 off 를 쓰세요",
                "0 では何も受け取りません。上限をなくすには off を使ってください",
                "0 表示什么都不接收；不设上限请用 off",
                "0 表示什麼都不接收；不設上限請用 off",
                "0 nimmt nichts an; off für keine Grenze verwenden",
                "0 n'accepte rien ; utilisez off pour aucune limite",
                "0 no acepta nada; use off para no poner límite",
            ],
            E::SizeTooLarge => [
                "{a} is too large",
                "너무 큽니다: {a}",
                "大きすぎます: {a}",
                "{a} 太大",
                "{a} 太大",
                "{a} ist zu groß",
                "{a} est trop grand",
                "{a} es demasiado grande",
            ],
            E::NotAddress => [
                "{a}: {b}",
                "주소와 포트(IP:PORT)가 아닙니다: {a}",
                "アドレスとポート(IP:PORT)ではありません: {a}",
                "{a} 不是地址和端口(IP:PORT)",
                "{a} 不是位址和連接埠(IP:PORT)",
                "{a} ist keine Adresse mit Port (IP:PORT)",
                "{a} n'est pas une adresse avec port (IP:PORT)",
                "{a} no es una dirección con puerto (IP:PORT)",
            ],
            E::NotNumber => [
                "{a}: {b}",
                "올바른 숫자가 아닙니다: {a}",
                "正しい数値ではありません: {a}",
                "{a} 不是有效的数字",
                "{a} 不是有效的數字",
                "{a} ist keine gültige Zahl",
                "{a} n'est pas un nombre valide",
                "{a} no es un número válido",
            ],
            E::BadSide => [
                "unknown side {a}, expected left/right/top/bottom",
                "알 수 없는 위치입니다: {a} (left, right, top, bottom 중 하나)",
                "不明な位置です: {a} (left/right/top/bottom のいずれか)",
                "未知的位置 {a}，应为 left/right/top/bottom",
                "未知的位置 {a}，應為 left/right/top/bottom",
                "unbekannte Seite {a}, erwartet left/right/top/bottom",
                "côté inconnu {a}, attendu left/right/top/bottom",
                "lado desconocido {a}, se esperaba left/right/top/bottom",
            ],
            E::BadAlign => [
                "unknown align {a}, expected proportional/top/center/bottom",
                "알 수 없는 정렬입니다: {a} (proportional, top, center, bottom 중 하나)",
                "不明な揃え方です: {a} (proportional/top/center/bottom のいずれか)",
                "未知的对齐方式 {a}，应为 proportional/top/center/bottom",
                "未知的對齊方式 {a}，應為 proportional/top/center/bottom",
                "unbekannte Ausrichtung {a}, erwartet proportional/top/center/bottom",
                "alignement inconnu {a}, attendu proportional/top/center/bottom",
                "alineación desconocida {a}, se esperaba proportional/top/center/bottom",
            ],
            E::NotHostPort => [
                "{a} is not HOST[:PORT]",
                "HOST[:PORT] 형식이 아닙니다: {a}",
                "HOST[:PORT] の形式ではありません: {a}",
                "{a} 不是 HOST[:PORT] 格式",
                "{a} 不是 HOST[:PORT] 格式",
                "{a} ist nicht HOST[:PORT]",
                "{a} n'est pas de la forme HOST[:PORT]",
                "{a} no tiene la forma HOST[:PORT]",
            ],
            E::BadRole => [
                "role: {a} is not server or client",
                "role 값은 server 또는 client 여야 합니다: {a}",
                "role は server か client にしてください: {a}",
                "role 必须是 server 或 client，而不是 {a}",
                "role 必須是 server 或 client，而不是 {a}",
                "role: {a} ist weder server noch client",
                "role : {a} n'est ni server ni client",
                "role: {a} no es server ni client",
            ],
            E::BadLanguage => [
                "language: {a} is not one of system, en, ko, ja, zh-CN, zh-TW, de, fr, es",
                "language 값은 system, en, ko, ja, zh-CN, zh-TW, de, fr, es 중 하나여야 합니다: {a}",
                "language は system, en, ko, ja, zh-CN, zh-TW, de, fr, es のいずれかにしてください: {a}",
                "language 必须是 system、en、ko、ja、zh-CN、zh-TW、de、fr、es 之一，而不是 {a}",
                "language 必須是 system、en、ko、ja、zh-CN、zh-TW、de、fr、es 之一，而不是 {a}",
                "language: {a} ist keiner von system, en, ko, ja, zh-CN, zh-TW, de, fr, es",
                "language : {a} n'est pas l'un de system, en, ko, ja, zh-CN, zh-TW, de, fr, es",
                "language: {a} no es uno de system, en, ko, ja, zh-CN, zh-TW, de, fr, es",
            ],
            E::BadNotify => [
                "notify: {a} is not on or off",
                "notify 값은 on 또는 off 여야 합니다: {a}",
                "notify は on か off にしてください: {a}",
                "notify 必须是 on 或 off，而不是 {a}",
                "notify 必須是 on 或 off，而不是 {a}",
                "notify: {a} ist weder on noch off",
                "notify : {a} n'est ni on ni off",
                "notify: {a} no es on ni off",
            ],
            E::ClientMonitor => [
                "client_monitor is not supported yet",
                "client_monitor 키는 아직 지원하지 않습니다",
                "client_monitor はまだ使えません",
                "暂不支持 client_monitor",
                "暫不支援 client_monitor",
                "client_monitor wird noch nicht unterstützt",
                "client_monitor n'est pas encore pris en charge",
                "client_monitor aún no está disponible",
            ],
            E::UnknownKey => [
                "unknown key {a}",
                "알 수 없는 키입니다: {a}",
                "不明なキーです: {a}",
                "未知的键 {a}",
                "未知的鍵 {a}",
                "unbekannter Schlüssel {a}",
                "clé inconnue {a}",
                "clave desconocida {a}",
            ],
            E::BadName => [
                "client name {a}: use letters, digits, '-', '_' or '.'",
                "클라이언트 이름 {a}: 글자, 숫자, '-', '_', '.' 만 쓸 수 있습니다",
                "クライアント名 {a}: 文字、数字、'-'、'_'、'.' だけが使えます",
                "客户端名称 {a}：只能使用文字、数字、'-'、'_' 和 '.'",
                "用戶端名稱 {a}：只能使用文字、數字、'-'、'_' 和 '.'",
                "Client-Name {a}: nur Buchstaben, Ziffern, '-', '_' und '.'",
                "nom de client {a} : utilisez des lettres, des chiffres, '-', '_' et '.'",
                "nombre de cliente {a}: use letras, dígitos, '-', '_' y '.'",
            ],
            E::ServerName => [
                "\"server\" cannot be a client name",
                "클라이언트 이름으로 \"server\" 는 쓸 수 없습니다",
                "\"server\" はクライアント名に使えません",
                "\"server\" 不能用作客户端名称",
                "\"server\" 不能用作用戶端名稱",
                "\"server\" kann kein Client-Name sein",
                "\"server\" ne peut pas être un nom de client",
                "\"server\" no puede ser un nombre de cliente",
            ],
            E::NoEquals => [
                "expected `key = value`, got {a}",
                "`key = value` 형식이 아닙니다: {a}",
                "`key = value` の形式ではありません: {a}",
                "应为 `key = value`，实际为 {a}",
                "應為 `key = value`，實際為 {a}",
                "`key = value` erwartet, {a} erhalten",
                "`key = value` attendu, reçu {a}",
                "se esperaba `key = value`, se obtuvo {a}",
            ],
            E::SetTwice => [
                "{a} is already set on line {b}",
                "{b}번째 줄에서 이미 설정한 키입니다: {a}",
                "{a} は {b} 行目ですでに設定されています",
                "{a} 已在第 {b} 行设置",
                "{a} 已在第 {b} 行設定",
                "{a} ist schon in Zeile {b} gesetzt",
                "{a} est déjà défini à la ligne {b}",
                "{a} ya está definido en la línea {b}",
            ],
            E::NoValue => [
                "{a} has no value",
                "값이 없습니다: {a}",
                "{a} に値がありません",
                "{a} 没有值",
                "{a} 沒有值",
                "{a} hat keinen Wert",
                "{a} n'a pas de valeur",
                "{a} no tiene valor",
            ],
            E::Line => [
                "line {a}: {b}",
                "{a}번째 줄: {b}",
                "{a} 行目: {b}",
                "第 {a} 行：{b}",
                "第 {a} 行：{b}",
                "Zeile {a}: {b}",
                "ligne {a} : {b}",
                "línea {a}: {b}",
            ],
            E::Key => [
                "{a}: {b}",
                "{a}: {b}",
                "{a}: {b}",
                "{a}：{b}",
                "{a}：{b}",
                "{a}: {b}",
                "{a} : {b}",
                "{a}: {b}",
            ],
            E::File => [
                "{a}: {b}",
                "{a} 파일: {b}",
                "ファイル {a}: {b}",
                "文件 {a}：{b}",
                "檔案 {a}：{b}",
                "Datei {a}: {b}",
                "fichier {a} : {b}",
                "archivo {a}: {b}",
            ],
            E::Read => [
                "{a}: {b}",
                "{a} 파일을 읽을 수 없습니다: {b}",
                "{a} を読み込めません: {b}",
                "无法读取 {a}：{b}",
                "無法讀取 {a}：{b}",
                "{a} lässt sich nicht lesen: {b}",
                "impossible de lire {a} : {b}",
                "no se puede leer {a}: {b}",
            ],
            E::Write => [
                "{a}: {b}",
                "{a} 파일에 쓸 수 없습니다: {b}",
                "{a} に書き込めません: {b}",
                "无法写入 {a}：{b}",
                "無法寫入 {a}：{b}",
                "{a} lässt sich nicht schreiben: {b}",
                "impossible d'écrire {a} : {b}",
                "no se puede escribir {a}: {b}",
            ],
            E::KeyFile => [
                "{a}: {b}",
                "서버 키 파일 {a}를 읽거나 만들 수 없습니다: {b}",
                "サーバーの鍵ファイル {a} を読み込めず、作ることもできません: {b}",
                "无法读取或创建服务器密钥文件 {a}：{b}",
                "無法讀取或建立伺服器金鑰檔案 {a}：{b}",
                "Die Schlüsseldatei des Servers {a} lässt sich weder lesen noch anlegen: {b}",
                "impossible de lire ou de créer la clé du serveur {a} : {b}",
                "no se puede leer ni crear la clave del servidor {a}: {b}",
            ],
            E::NoKeyFolder => [
                "no settings folder to keep the server's key in: set HOME (APPDATA on Windows)",
                "서버 키를 둘 설정 폴더가 없습니다. HOME 환경 변수(Windows 는 APPDATA)를 설정하세요",
                "サーバーの鍵を置く設定フォルダーがありません。環境変数 HOME (Windows では APPDATA) \
                 を設定してください",
                "没有可存放服务器密钥的设置文件夹：请设置环境变量 HOME(Windows 上为 APPDATA)",
                "沒有可存放伺服器金鑰的設定資料夾：請設定環境變數 HOME(Windows 上為 APPDATA)",
                "kein Einstellungsordner für den Schlüssel des Servers: HOME setzen (unter Windows \
                 APPDATA)",
                "aucun dossier de réglages où garder la clé du serveur : définissez HOME (APPDATA \
                 sous Windows)",
                "no hay carpeta de ajustes donde guardar la clave del servidor: defina HOME \
                 (APPDATA en Windows)",
            ],
            E::OtherKey => [
                "secret: this pairing string names the key {a}, and this server's is {b}: \
                 it was made on another computer, or before this server's key was made anew. \
                 Press New in this server's settings window (or run `floe pair --save` here) \
                 and paste the new one on each client",
                "이 페어링 문자열에 적힌 서버 키는 {a}인데, 이 서버의 키는 {b}입니다. 다른 \
                 컴퓨터에서 만들었거나 이 서버의 키를 새로 만들기 전에 만든 문자열입니다. 이 서버의 \
                 설정 창에서 새로 만들기를 누르고(또는 여기서 `floe pair --save` 실행) 새 문자열을 \
                 각 클라이언트에 붙여 넣으세요",
                "このペアリング文字列が示す鍵は {a} ですが、このサーバーの鍵は {b} です。ほかの\
                 コンピューターで作られたか、このサーバーの鍵が作り直される前に作られたものです。\
                 このサーバーの設定ウィンドウで新規作成を押し(またはここで `floe pair --save` を\
                 実行し)、新しいものを各クライアントに貼り付けてください",
                "此配对字符串指明的服务器密钥是 {a}，而本服务器的是 {b}：它是在另一台电脑上生成的，\
                 或是在本服务器的密钥重新生成之前生成的。请在本服务器的设置窗口中点新建(或在此运行 \
                 `floe pair --save`)，再把新的粘贴到每台客户端",
                "此配對字串指明的伺服器金鑰是 {a}，而本伺服器的是 {b}：它是在另一台電腦上產生的，\
                 或是在本伺服器的金鑰重新產生之前產生的。請在本伺服器的設定視窗中按新建(或在此執行 \
                 `floe pair --save`)，再把新的貼到每台用戶端",
                "Diese Kopplungszeichenfolge nennt den Schlüssel {a}, der dieses Servers ist {b}: \
                 Sie wurde auf einem anderen Computer erzeugt oder bevor der Schlüssel dieses \
                 Servers neu erzeugt wurde. Im Einstellungsfenster dieses Servers Neu drücken \
                 (oder hier `floe pair --save` ausführen) und die neue auf jedem Client einfügen",
                "Cette chaîne d'appairage indique la clé {a}, et celle de ce serveur est {b} : \
                 elle a été créée sur un autre ordinateur, ou avant que la clé de ce serveur soit \
                 refaite. Appuyez sur Nouveau dans la fenêtre des réglages de ce serveur (ou lancez \
                 `floe pair --save` ici) et collez la nouvelle sur chaque client",
                "Esta cadena de emparejamiento indica la clave {a}, y la de este servidor es {b}: \
                 se creó en otro equipo o antes de que se rehiciera la clave de este servidor. \
                 Pulse Nuevo en la ventana de ajustes de este servidor (o ejecute \
                 `floe pair --save` aquí) y pegue la nueva en cada cliente",
            ],
            E::OrIn => [
                " (or `{a}` in {b})",
                " (또는 {b}의 `{a}`)",
                " (または {b} の `{a}`)",
                "(或 {b} 中的 `{a}`)",
                "(或 {b} 中的 `{a}`)",
                " (oder `{a}` in {b})",
                " (ou `{a}` dans {b})",
                " (o `{a}` en {b})",
            ],
            E::NoSecret => [
                "--secret is required{a} (make one with `floe pair --save`)",
                "--secret 값이 필요합니다{a}. `floe pair --save` 로 만드세요",
                "--secret が必要です{a}。`floe pair --save` で作ってください",
                "需要 --secret{a}(用 `floe pair --save` 生成)",
                "需要 --secret{a}(用 `floe pair --save` 產生)",
                "--secret fehlt{a} (mit `floe pair --save` erzeugen)",
                "--secret est requis{a} (créez-le avec `floe pair --save`)",
                "falta --secret{a} (créelo con `floe pair --save`)",
            ],
            E::NoSide => [
                "--side is required{a}",
                "--side 값이 필요합니다{a}",
                "--side が必要です{a}",
                "需要 --side{a}",
                "需要 --side{a}",
                "--side fehlt{a}",
                "--side est requis{a}",
                "falta --side{a}",
            ],
            E::NeedsSide => [
                "align, offset and server_monitor need --side{a}",
                "align, offset, server_monitor 를 쓰려면 --side 값이 필요합니다{a}",
                "align、offset、server_monitor には --side が必要です{a}",
                "align、offset 和 server_monitor 需要 --side{a}",
                "align、offset 和 server_monitor 需要 --side{a}",
                "align, offset und server_monitor brauchen --side{a}",
                "align, offset et server_monitor nécessitent --side{a}",
                "align, offset y server_monitor necesitan --side{a}",
            ],
            E::NoClientSide => [
                "client.{a}.side is required",
                "client.{a}.side 값이 필요합니다",
                "client.{a}.side が必要です",
                "需要 client.{a}.side",
                "需要 client.{a}.side",
                "client.{a}.side fehlt",
                "client.{a}.side est requis",
                "falta client.{a}.side",
            ],
            E::OffsetNeedsAlign => [
                "offset needs align = top, center or bottom",
                "offset 을 쓰려면 align 이 top, center, bottom 중 하나여야 합니다",
                "offset を使うには align を top、center、bottom のいずれかにしてください",
                "使用 offset 时 align 必须是 top、center 或 bottom",
                "使用 offset 時 align 必須是 top、center 或 bottom",
                "offset braucht align = top, center oder bottom",
                "offset nécessite align = top, center ou bottom",
                "offset necesita align = top, center o bottom",
            ],
            E::PlanEmpty => [
                "no client screen is placed",
                "배치한 클라이언트 화면이 없습니다",
                "配置されたクライアント画面がありません",
                "没有放置任何客户端屏幕",
                "沒有放置任何用戶端螢幕",
                "kein Client-Bildschirm ist platziert",
                "aucun écran client n'est placé",
                "no hay ninguna pantalla de cliente colocada",
            ],
            E::PlanEmptyName => [
                "a client name is empty",
                "비어 있는 클라이언트 이름이 있습니다",
                "空のクライアント名があります",
                "有客户端名称为空",
                "有用戶端名稱為空",
                "ein Client-Name ist leer",
                "un nom de client est vide",
                "un nombre de cliente está vacío",
            ],
            E::PlanTwice => [
                "client {a} is placed twice",
                "두 번 배치된 클라이언트가 있습니다: {a}",
                "クライアント {a} が二回配置されています",
                "客户端 {a} 被放置了两次",
                "用戶端 {a} 被放置了兩次",
                "Client {a} ist doppelt platziert",
                "le client {a} est placé deux fois",
                "el cliente {a} está colocado dos veces",
            ],
            E::PlanUnnamedOf => [
                "the unnamed client can only be next to the server",
                "이름 없는 클라이언트는 서버 옆에만 둘 수 있습니다",
                "名前のないクライアントはサーバーの隣にしか置けません",
                "未命名的客户端只能放在服务器旁边",
                "未命名的用戶端只能放在伺服器旁邊",
                "der unbenannte Client kann nur neben dem Server liegen",
                "le client sans nom ne peut être qu'à côté du serveur",
                "el cliente sin nombre solo puede estar junto al servidor",
            ],
            E::PlanClient => [
                "client {a}: {b}",
                "클라이언트 {a}: {b}",
                "クライアント {a}: {b}",
                "客户端 {a}：{b}",
                "用戶端 {a}：{b}",
                "Client {a}: {b}",
                "client {a} : {b}",
                "cliente {a}: {b}",
            ],
            E::PlanMonitorOf => [
                "server_monitor is only for a client next to the server",
                "server_monitor 는 서버 바로 옆 클라이언트에만 쓸 수 있습니다",
                "server_monitor はサーバーの隣のクライアントにだけ使えます",
                "server_monitor 只用于紧挨服务器的客户端",
                "server_monitor 只用於緊鄰伺服器的用戶端",
                "server_monitor gilt nur für einen Client neben dem Server",
                "server_monitor ne vaut que pour un client à côté du serveur",
                "server_monitor solo sirve para un cliente junto al servidor",
            ],
            E::PlanNotPlaced => [
                "client {a} is next to {b}, which is not placed",
                "클라이언트 {a}: 붙을 대상인 {b} 화면이 배치되어 있지 않습니다",
                "クライアント {a} の隣にあるはずの {b} が配置されていません",
                "客户端 {a} 挨着 {b}，但 {b} 没有放置",
                "用戶端 {a} 挨著 {b}，但 {b} 沒有放置",
                "Client {a} liegt neben {b}, das nicht platziert ist",
                "le client {a} est à côté de {b}, qui n'est pas placé",
                "el cliente {a} está junto a {b}, que no está colocado",
            ],
            E::PlanNoWayBack => [
                "client {a} does not lead back to the server",
                "클라이언트 {a}: 붙은 화면을 따라가도 서버에 닿지 않습니다",
                "クライアント {a} からたどってもサーバーに戻れません",
                "从客户端 {a} 沿着屏幕无法回到服务器",
                "從用戶端 {a} 沿著螢幕無法回到伺服器",
                "Client {a} führt nicht zum Server zurück",
                "le client {a} ne ramène pas au serveur",
                "el cliente {a} no lleva de vuelta al servidor",
            ],
            E::Unnamed => [
                "(unnamed)",
                "(이름 없음)",
                "(名前なし)",
                "(未命名)",
                "(未命名)",
                "(unbenannt)",
                "(sans nom)",
                "(sin nombre)",
            ],
            E::ServerRequired => [
                "server is required: the server's HOST or HOST:PORT",
                "서버 주소를 넣으세요(HOST 또는 HOST:PORT)",
                "サーバーのアドレスを入力してください(HOST または HOST:PORT)",
                "请填写服务器地址(HOST 或 HOST:PORT)",
                "請填寫伺服器位址(HOST 或 HOST:PORT)",
                "Server angeben: HOST oder HOST:PORT des Servers",
                "indiquez le serveur : son HOST ou HOST:PORT",
                "indique el servidor: su HOST o HOST:PORT",
            ],
            E::NotAPort => [
                "listen: {a} is not a port (1-65535)",
                "포트 번호가 아닙니다(1-65535): {a}",
                "ポート番号ではありません(1-65535): {a}",
                "{a} 不是端口号(1-65535)",
                "{a} 不是連接埠號碼(1-65535)",
                "{a} ist kein Port (1-65535)",
                "{a} n'est pas un port (1-65535)",
                "{a} no es un puerto (1-65535)",
            ],
            E::NoScreen => [
                "layout: add a client screen",
                "클라이언트 화면을 하나 추가하세요",
                "クライアントの画面を追加してください",
                "请添加一个客户端屏幕",
                "請新增一個用戶端螢幕",
                "einen Client-Bildschirm hinzufügen",
                "ajoutez un écran client",
                "añada una pantalla de cliente",
            ],
            E::Layout => [
                "layout: {a}",
                "화면 배치: {a}",
                "画面の配置: {a}",
                "屏幕布局：{a}",
                "螢幕配置：{a}",
                "Bildschirmanordnung: {a}",
                "disposition des écrans : {a}",
                "disposición de pantallas: {a}",
            ],
            E::NoFolder => [
                "no settings folder: set HOME (APPDATA on Windows)",
                "설정 폴더가 없습니다. HOME 환경 변수(Windows 는 APPDATA)를 설정하세요",
                "設定フォルダーがありません。環境変数 HOME (Windows では APPDATA) を設定してください",
                "没有设置文件夹：请设置环境变量 HOME(Windows 上为 APPDATA)",
                "沒有設定資料夾：請設定環境變數 HOME(Windows 上為 APPDATA)",
                "kein Einstellungsordner: HOME setzen (unter Windows APPDATA)",
                "aucun dossier de réglages : définissez HOME (APPDATA sous Windows)",
                "no hay carpeta de ajustes: defina HOME (APPDATA en Windows)",
            ],
            E::NoRandom => [
                "no random numbers from the system",
                "시스템에서 난수를 받지 못했습니다",
                "システムから乱数を得られません",
                "无法从系统获取随机数",
                "無法從系統取得隨機數",
                "das System liefert keine Zufallszahlen",
                "le système ne fournit pas de nombres aléatoires",
                "el sistema no da números aleatorios",
            ],
            E::HelperNotWindows => [
                "The lock screen helper is for Windows",
                "잠금 화면 도우미는 Windows 전용입니다",
                "ロック画面ヘルパーは Windows 専用です",
                "锁屏助手仅适用于 Windows",
                "鎖定畫面助手僅適用於 Windows",
                "Den Sperrbildschirm-Helfer gibt es nur unter Windows",
                "L'assistant de l'écran de verrouillage est réservé à Windows",
                "El asistente de la pantalla de bloqueo es solo para Windows",
            ],
            E::HelperNoProgram => [
                "Cannot find this program: {a}",
                "이 프로그램의 위치를 찾을 수 없습니다: {a}",
                "このプログラムの場所がわかりません: {a}",
                "找不到本程序的位置：{a}",
                "找不到本程式的位置：{a}",
                "Dieses Programm ist nicht auffindbar: {a}",
                "Impossible de trouver ce programme : {a}",
                "No se encuentra este programa: {a}",
            ],
            E::HelperCannotAsk => [
                "Cannot ask for administrator approval: {a}",
                "관리자 승인을 요청할 수 없습니다: {a}",
                "管理者の承認を求められません: {a}",
                "无法请求管理员批准：{a}",
                "無法請求管理員核准：{a}",
                "Die Zustimmung des Administrators lässt sich nicht anfragen: {a}",
                "Impossible de demander l'accord de l'administrateur : {a}",
                "No se puede pedir la aprobación del administrador: {a}",
            ],
            E::HelperNotStarted => [
                "The elevated program did not start",
                "관리자 권한으로 실행한 프로그램이 시작되지 않았습니다",
                "管理者として実行したプログラムが起動しませんでした",
                "以管理员身份运行的程序没有启动",
                "以管理員身分執行的程式沒有啟動",
                "Das Programm mit Administratorrechten ist nicht gestartet",
                "Le programme lancé en administrateur n'a pas démarré",
                "El programa con permisos de administrador no se inició",
            ],
            E::HelperNoFolder => [
                "No settings folder: set APPDATA",
                "설정 폴더가 없습니다. APPDATA 환경 변수를 설정하세요",
                "設定フォルダーがありません。環境変数 APPDATA を設定してください",
                "没有设置文件夹：请设置环境变量 APPDATA",
                "沒有設定資料夾：請設定環境變數 APPDATA",
                "Kein Einstellungsordner: APPDATA setzen",
                "Aucun dossier de réglages : définissez APPDATA",
                "No hay carpeta de ajustes: defina APPDATA",
            ],
            E::InstallFailed => [
                "Not installed: {a}",
                "설치하지 못함: {a}",
                "インストールできませんでした: {a}",
                "未能安装：{a}",
                "未能安裝：{a}",
                "Nicht installiert: {a}",
                "Non installé : {a}",
                "No instalado: {a}",
            ],
            E::UninstallFailed => [
                "Not uninstalled: {a}",
                "삭제하지 못함: {a}",
                "アンインストールできませんでした: {a}",
                "未能卸载：{a}",
                "未能解除安裝：{a}",
                "Nicht deinstalliert: {a}",
                "Non désinstallé : {a}",
                "No desinstalado: {a}",
            ],
            E::AutostartFailed => [
                "Start at login not changed: {a}",
                "로그인할 때 시작 설정을 바꾸지 못함: {a}",
                "ログイン時の起動を切り替えられませんでした: {a}",
                "未能更改登录时启动：{a}",
                "未能變更登入時啟動：{a}",
                "Start beim Anmelden nicht geändert: {a}",
                "Lancement à l'ouverture de session non modifié : {a}",
                "No se cambió el inicio al iniciar sesión: {a}",
            ],
            E::CheckFailed => [
                "Cannot check for updates: {a}",
                "업데이트를 확인할 수 없음: {a}",
                "アップデートを確認できません: {a}",
                "无法检查更新：{a}",
                "無法檢查更新：{a}",
                "Suche nach Aktualisierungen nicht möglich: {a}",
                "Impossible de rechercher les mises à jour : {a}",
                "No se pueden buscar actualizaciones: {a}",
            ],
            E::UpdateFailed => [
                "Not updated: {a}",
                "업데이트하지 못함: {a}",
                "アップデートできませんでした: {a}",
                "未能更新：{a}",
                "未能更新：{a}",
                "Nicht aktualisiert: {a}",
                "Non mis à jour : {a}",
                "No actualizado: {a}",
            ],
            E::CannotConnect => [
                "Cannot connect to {a}: {b}",
                "{a}에 연결할 수 없습니다: {b}",
                "{a} に接続できません: {b}",
                "无法连接到 {a}：{b}",
                "無法連線到 {a}：{b}",
                "Keine Verbindung zu {a}: {b}",
                "Connexion à {a} impossible : {b}",
                "No se puede conectar a {a}: {b}",
            ],
            E::ClientNameBad => [
                "name {a}: use letters, digits, '-', '_' or '.'",
                "이름 {a}: 글자, 숫자, '-', '_', '.' 만 쓸 수 있습니다",
                "名前 {a}: 文字、数字、'-'、'_'、'.' だけが使えます",
                "名称 {a}：只能使用文字、数字、'-'、'_' 和 '.'",
                "名稱 {a}：只能使用文字、數字、'-'、'_' 和 '.'",
                "Name {a}: nur Buchstaben, Ziffern, '-', '_' und '.'",
                "nom {a} : utilisez des lettres, des chiffres, '-', '_' et '.'",
                "nombre {a}: use letras, dígitos, '-', '_' y '.'",
            ],
            E::ClientNameLong => [
                "name {a}: use up to {b} letters, digits, '-', '_' or '.'",
                "이름 {a}: 글자, 숫자, '-', '_', '.' 로 {b}자까지 쓸 수 있습니다",
                "名前 {a}: 文字、数字、'-'、'_'、'.' で {b} 文字まで使えます",
                "名称 {a}：最多 {b} 个字符，只能使用文字、数字、'-'、'_' 和 '.'",
                "名稱 {a}：最多 {b} 個字元，只能使用文字、數字、'-'、'_' 和 '.'",
                "Name {a}: höchstens {b} Buchstaben, Ziffern, '-', '_' oder '.'",
                "nom {a} : {b} lettres, chiffres, '-', '_' ou '.' au plus",
                "nombre {a}: hasta {b} letras, dígitos, '-', '_' o '.'",
            ],
        }
    }

    pub fn text(self, lang: Lang) -> &'static str {
        let i = Lang::ALL.iter().position(|l| *l == lang).unwrap_or(0);
        self.all()[i]
    }

    /// The text in `lang` with `{a}` and `{b}` filled in.
    pub fn fill(self, lang: Lang, a: &str, b: &str) -> String {
        self.text(lang).replace("{a}", a).replace("{b}", b)
    }
}

/// `v` quoted, as the English says a value.
fn quoted(v: &str) -> String {
    format!("{v:?}")
}

/// " (or `key` in PATH)" in `lang`, or nothing without a path.
fn or_in(key: &str, path: &Option<std::path::PathBuf>, lang: Lang) -> String {
    match path {
        Some(p) => E::OrIn.fill(lang, key, &p.display().to_string()),
        None => String::new(),
    }
}

/// What a settings error says in `lang`.
pub fn config(e: &Error, lang: Lang) -> String {
    let one = |k: E, a: &str| k.fill(lang, a, "");
    match e {
        Error::WeakSecret => E::WeakSecret.text(lang).to_string(),
        Error::NotASize(t) => one(E::NotASize, &quoted(t)),
        Error::ZeroSize => E::ZeroSize.text(lang).to_string(),
        Error::SizeTooLarge(t) => one(E::SizeTooLarge, &quoted(t)),
        Error::NotAddress(v, why) => E::NotAddress.fill(lang, &quoted(v), why),
        Error::NotNumber(v, why) => E::NotNumber.fill(lang, &quoted(v), why),
        Error::BadSide(v) => one(E::BadSide, &quoted(v)),
        Error::BadAlign(v) => one(E::BadAlign, &quoted(v)),
        Error::NotHostPort(v) => one(E::NotHostPort, &quoted(v)),
        Error::BadRole(v) => one(E::BadRole, &quoted(v)),
        Error::BadLanguage(v) => one(E::BadLanguage, &quoted(v)),
        Error::BadNotify(v) => one(E::BadNotify, &quoted(v)),
        Error::ClientMonitor => E::ClientMonitor.text(lang).to_string(),
        Error::UnknownKey(k) => one(E::UnknownKey, &quoted(k)),
        Error::BadName(n) => one(E::BadName, &quoted(n)),
        Error::ServerName => E::ServerName.text(lang).to_string(),
        Error::NoEquals(t) => one(E::NoEquals, &quoted(t)),
        Error::SetTwice { key, first } => E::SetTwice.fill(lang, key, &first.to_string()),
        Error::NoValue(k) => one(E::NoValue, k),
        Error::Line(n, e) => E::Line.fill(lang, &n.to_string(), &config(e, lang)),
        Error::Key(k, e) => E::Key.fill(lang, k, &config(e, lang)),
        Error::File(p, e) => E::File.fill(lang, &p.display().to_string(), &config(e, lang)),
        Error::Read(p, why) => E::Read.fill(lang, &p.display().to_string(), why),
        Error::Write(p, why) => E::Write.fill(lang, &p.display().to_string(), why),
        Error::KeyFile(p, why) => E::KeyFile.fill(lang, &p.display().to_string(), why),
        Error::NoKeyFolder => E::NoKeyFolder.text(lang).to_string(),
        Error::OtherKey { named, ours } => E::OtherKey.fill(lang, named, ours),
        Error::NoSecret(p) => one(E::NoSecret, &or_in("secret", p, lang)),
        Error::NoSide(p) => one(E::NoSide, &or_in("side", p, lang)),
        Error::NeedsSide(p) => one(E::NeedsSide, &or_in("side", p, lang)),
        Error::NoClientSide(n) => one(E::NoClientSide, n),
        Error::OffsetNeedsAlign => E::OffsetNeedsAlign.text(lang).to_string(),
        Error::Layout(e) => plan(e, lang),
    }
}

/// What a layout error says in `lang`.
pub fn plan(e: &PlanError, lang: Lang) -> String {
    let name = |n: &Option<String>| n.clone().unwrap_or_else(|| E::Unnamed.text(lang).into());
    let client = |n: &Option<String>, why: E| E::PlanClient.fill(lang, &name(n), why.text(lang));
    match e {
        PlanError::Empty => E::PlanEmpty.text(lang).to_string(),
        PlanError::EmptyName => E::PlanEmptyName.text(lang).to_string(),
        PlanError::ServerName => E::ServerName.text(lang).to_string(),
        PlanError::Twice(n) => E::PlanTwice.fill(lang, &name(n), ""),
        PlanError::UnnamedOf => E::PlanUnnamedOf.text(lang).to_string(),
        PlanError::OffsetProportional(n) => client(n, E::OffsetNeedsAlign),
        PlanError::MonitorOf(n) => client(n, E::PlanMonitorOf),
        PlanError::NotPlaced { client, of } => {
            E::PlanNotPlaced.fill(lang, &name(client), &quoted(of))
        }
        PlanError::NoWayBack(n) => E::PlanNoWayBack.fill(lang, &name(n), ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// One of each settings error; the match fails to build when one is
    /// added and not given here.
    fn config_errors() -> Vec<Error> {
        let path = || PathBuf::from("/cfg/floe.conf");
        let all = vec![
            Error::WeakSecret,
            Error::NotASize("12X".into()),
            Error::ZeroSize,
            Error::SizeTooLarge("99999999T".into()),
            Error::NotAddress("x".into(), "invalid socket address syntax".into()),
            Error::NotNumber("x".into(), "invalid digit found in string".into()),
            Error::BadSide("middle".into()),
            Error::BadAlign("middle".into()),
            Error::NotHostPort("a b".into()),
            Error::BadRole("both".into()),
            Error::BadLanguage("xx".into()),
            Error::BadNotify("maybe".into()),
            Error::ClientMonitor,
            Error::UnknownKey("colour".into()),
            Error::BadName("a b".into()),
            Error::ServerName,
            Error::NoEquals("side".into()),
            Error::SetTwice {
                key: "side".into(),
                first: 1,
            },
            Error::NoValue("side".into()),
            Error::Line(2, Box::new(Error::NoValue("side".into()))),
            Error::Key("max_copy_size".into(), Box::new(Error::ZeroSize)),
            Error::File(path(), Box::new(Error::ZeroSize)),
            Error::Read(path(), "Permission denied (os error 13)".into()),
            Error::Write(path(), "Permission denied (os error 13)".into()),
            Error::KeyFile(path(), "Permission denied (os error 13)".into()),
            Error::NoKeyFolder,
            Error::OtherKey {
                named: "aaaaa".into(),
                ours: "bbbbb".into(),
            },
            Error::NoSecret(Some(path())),
            Error::NoSide(None),
            Error::NeedsSide(Some(path())),
            Error::NoClientSide("desk".into()),
            Error::OffsetNeedsAlign,
            Error::Layout(PlanError::Empty),
        ];
        for e in &all {
            match e {
                Error::WeakSecret
                | Error::NotASize(_)
                | Error::ZeroSize
                | Error::SizeTooLarge(_)
                | Error::NotAddress(..)
                | Error::NotNumber(..)
                | Error::BadSide(_)
                | Error::BadAlign(_)
                | Error::NotHostPort(_)
                | Error::BadRole(_)
                | Error::BadLanguage(_)
                | Error::BadNotify(_)
                | Error::ClientMonitor
                | Error::UnknownKey(_)
                | Error::BadName(_)
                | Error::ServerName
                | Error::NoEquals(_)
                | Error::SetTwice { .. }
                | Error::NoValue(_)
                | Error::Line(..)
                | Error::Key(..)
                | Error::File(..)
                | Error::Read(..)
                | Error::Write(..)
                | Error::KeyFile(..)
                | Error::NoKeyFolder
                | Error::OtherKey { .. }
                | Error::NoSecret(_)
                | Error::NoSide(_)
                | Error::NeedsSide(_)
                | Error::NoClientSide(_)
                | Error::OffsetNeedsAlign
                | Error::Layout(_) => {}
            }
        }
        all
    }

    /// One of each layout error, as [`config_errors`].
    fn plan_errors() -> Vec<PlanError> {
        let all = vec![
            PlanError::Empty,
            PlanError::EmptyName,
            PlanError::ServerName,
            PlanError::Twice(None),
            PlanError::Twice(Some("desk".into())),
            PlanError::UnnamedOf,
            PlanError::OffsetProportional(Some("desk".into())),
            PlanError::MonitorOf(None),
            PlanError::NotPlaced {
                client: Some("desk".into()),
                of: "laptop".into(),
            },
            PlanError::NoWayBack(Some("desk".into())),
        ];
        for e in &all {
            match e {
                PlanError::Empty
                | PlanError::EmptyName
                | PlanError::ServerName
                | PlanError::Twice(_)
                | PlanError::UnnamedOf
                | PlanError::OffsetProportional(_)
                | PlanError::MonitorOf(_)
                | PlanError::NotPlaced { .. }
                | PlanError::NoWayBack(_) => {}
            }
        }
        all
    }

    #[test]
    fn english_is_what_the_command_line_says() {
        for e in config_errors() {
            assert_eq!(config(&e, Lang::En), e.to_string());
        }
        for e in plan_errors() {
            assert_eq!(plan(&e, Lang::En), e.to_string());
        }
    }

    #[test]
    fn every_error_is_said_in_every_language() {
        let said: Vec<(String, Vec<String>)> = config_errors()
            .iter()
            .map(|e| {
                let all = Lang::ALL.iter().map(|&l| config(e, l)).collect();
                (format!("{e:?}"), all)
            })
            .chain(plan_errors().iter().map(|e| {
                let all = Lang::ALL.iter().map(|&l| plan(e, l)).collect();
                (format!("{e:?}"), all)
            }))
            .collect();
        for (what, texts) in said {
            let en = &texts[0];
            for (lang, t) in Lang::ALL.iter().zip(&texts).skip(1) {
                assert!(!t.trim().is_empty(), "{what} {lang:?}");
                assert_ne!(t, en, "{what} {lang:?}: as in English");
                assert!(
                    !t.contains("{a}") && !t.contains("{b}"),
                    "{what} {lang:?}: {t}"
                );
            }
        }
    }

    #[test]
    fn the_table_is_full() {
        for k in E::ALL {
            let en = k.text(Lang::En);
            for lang in Lang::ALL {
                let t = k.text(lang);
                assert!(!t.trim().is_empty(), "{k:?} {lang:?}");
                assert!(!t.contains('\u{2014}'), "{k:?} {lang:?}: em dash");
                // What fills a blank in English shows in every language,
                // but what a parser said, which the other languages say
                // in their own words.
                let parser = matches!(k, E::NotAddress | E::NotNumber);
                for b in ["{a}", "{b}"] {
                    if en.contains(b) && !(parser && b == "{b}") {
                        assert!(t.contains(b), "{k:?} {lang:?} lacks {b}");
                    }
                }
                // Only a few are the same words everywhere: a key and its
                // error.
                if lang != Lang::En && k != E::Key {
                    assert_ne!(t, en, "{k:?} {lang:?}: as in English");
                }
            }
        }
    }

    #[test]
    fn the_system_says_its_part_after_the_words_of_the_language() {
        let e = Error::Read(
            PathBuf::from("/cfg/floe.conf"),
            "Permission denied (os error 13)".into(),
        );
        assert_eq!(
            config(&e, Lang::Ko),
            "/cfg/floe.conf 파일을 읽을 수 없습니다: Permission denied (os error 13)"
        );
        let nested = Error::File(
            PathBuf::from("/cfg/floe.conf"),
            Box::new(Error::Line(3, Box::new(Error::UnknownKey("colour".into())))),
        );
        assert_eq!(
            config(&nested, Lang::Ko),
            "/cfg/floe.conf 파일: 3번째 줄: 알 수 없는 키입니다: \"colour\""
        );
        assert_eq!(
            plan(&PlanError::Twice(None), Lang::Ko),
            "두 번 배치된 클라이언트가 있습니다: (이름 없음)"
        );
    }
}
