//! The errors the settings and info windows show, in each language. The
//! English of a settings error is what the command line says of it; what
//! the system or a parser said is kept as it said it, after the words of
//! the window's language.

use std::path::Path;

use server::layout::PlanError;

use clip::files::list::{DEPTH_MAX, NAME_MAX, PART_MAX, shown};
use clip::files::notice::size_text;
use clip::files::{Fault, MAX_ENTRIES, NameFault, Reason};

use crate::config::Error;
use crate::i18n::Lang;
use crate::install::{Error as InstallError, Part};
use crate::update::Error as UpdateError;
use crate::update::PackageFailure;
use crate::update::release_sums::SumsError;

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
    BadTheme,
    BadNotify,
    BadSecureDesktop,
    BadCross,
    BadCrossKeys,
    BadHotkey,
    NotOnOff,
    NotAnEvery,
    ClientMonitor,
    UnknownKey,
    BadName,
    ServerName,
    BadProfileName,
    NoEquals,
    NotAPair,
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
    BadSplit,
    NoClientSide,
    OffsetNeedsAlign,
    PlanEmpty,
    PlanEmptyName,
    PlanTwice,
    PlanUnnamedOf,
    PlanClient,
    PlanMonitorOf,
    PlanSplitOf,
    PlanNotPlaced,
    PlanNoWayBack,
    Unnamed,
    ServerRequired,
    BadServer,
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
    HelperFirewall,
    HelperNotInstalled,
    HelperBadFolder,
    HelperNotReleased,
    MacFirewallBlocksAll,
    InstallFailed,
    UninstallFailed,
    AutostartFailed,
    CheckFailed,
    UpdateFailed,
    CannotConnect,
    ClientNameBad,
    ClientNameLong,
    PartCopyProgram,
    PartProgram,
    PartOldProgram,
    PartIcon,
    PartIconFolder,
    PartMenuEntry,
    PartMenuEntryFolder,
    PartAutostartEntry,
    PartAutostartFolder,
    PartAutostart,
    PartLaunchAgent,
    PartLaunchAgentFolder,
    PartStartMenuEntry,
    PartCopyPlaceholders,
    PartNotificationName,
    PartNotificationIcon,
    PartRunningFloe,
    PartHelper,
    PartReceivedFiles,
    PartSettings,
    PartPermissions,
    PartLog,
    PartLocks,
    InstMake,
    InstRemove,
    InstNoProgram,
    InstAskQuit,
    InstDidNotQuit,
    InstSpawn,
    InstEndedAtOnce,
    InstElevated,
    InstUnsupported,
    InstRegFailed,
    InstFirewall,
    InstMacFirewall,
    InstTool,
    InstAt,
    InstNotZip,
    InstZip64,
    InstZipEmpty,
    InstZipBroken,
    InstZipShort,
    InstZipOutside,
    InstZipLink,
    InstNoAppProgram,
    InstDownloadLink,
    InstNoRole,
    InstNotSetUp,
    UpdNoRelease,
    UpdNoAppRelease,
    UpdGet,
    UpdRead,
    UpdTooLarge,
    UpdNoTag,
    UpdNoAsset,
    UpdNoSig,
    UpdBadSig,
    UpdVersion,
    UpdManaged,
    UpdSystemPackages,
    UpdAurHelper,
    UpdOr,
    UpdPackage,
    UpdNoPkexec,
    UpdCancelled,
    UpdNotAuthorized,
    UpdPackageFailed,
    UpdNoSum,
    UpdSumDiffers,
    UpdChanged,
    UpdReplace,
    UpdNotRelease,
    SumsNotUtf8,
    SumsNoLine,
    SumsLines,
    SumsNotFirst,
    SumsBadLine,
    SumsNotVersion,
    SumsTagNotVersion,
    SumsDiffers,
    ReasonCopiesAtOnce,
    ReasonEntriesAtOnce,
    ReasonNamesAtOnce,
    ReasonAdminInFront,
    ReasonNothingToSend,
    NameEmpty,
    NameTooLong,
    NameChar,
    NameAbsolute,
    NameEmptyPart,
    NamePartTooLong,
    NamePartNotAllowed,
    NameDevice,
    FaultTooManyEntries,
    FaultFolderWithSize,
    FaultTwice,
    FaultBeforeFolder,
    FaultSizeOverflow,
    FaultTooDeep,
    FaultListing,
    FaultMaking,
    FaultFreeSpace,
    FaultCreating,
    FaultWriting,
    FaultNoSource,
    FaultOpen,
    FaultRead,
    FaultShorter,
    FaultAfterLast,
    FaultOutOfOrder,
    FaultPastFile,
    FaultPastTotal,
    FaultNoFile,
    FaultEndedShort,
    FaultSaid,
    NeedsAccess,
    NeedsAccessInput,
    NoSettingsWindow,
    NoInfoWindow,
    NoOpenGl,
    SetUpInFile,
    PortForbidden,
    NoCodeMade,
}

impl E {
    #[cfg(test)]
    const ALL: [E; 201] = [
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
        E::BadTheme,
        E::BadNotify,
        E::BadSecureDesktop,
        E::BadCross,
        E::BadCrossKeys,
        E::BadHotkey,
        E::NotOnOff,
        E::NotAnEvery,
        E::ClientMonitor,
        E::UnknownKey,
        E::BadName,
        E::ServerName,
        E::BadProfileName,
        E::NoEquals,
        E::NotAPair,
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
        E::BadSplit,
        E::NoClientSide,
        E::OffsetNeedsAlign,
        E::PlanEmpty,
        E::PlanEmptyName,
        E::PlanTwice,
        E::PlanUnnamedOf,
        E::PlanClient,
        E::PlanMonitorOf,
        E::PlanSplitOf,
        E::PlanNotPlaced,
        E::PlanNoWayBack,
        E::Unnamed,
        E::ServerRequired,
        E::BadServer,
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
        E::HelperFirewall,
        E::HelperNotInstalled,
        E::HelperBadFolder,
        E::HelperNotReleased,
        E::MacFirewallBlocksAll,
        E::InstallFailed,
        E::UninstallFailed,
        E::AutostartFailed,
        E::CheckFailed,
        E::UpdateFailed,
        E::CannotConnect,
        E::ClientNameBad,
        E::ClientNameLong,
        E::PartCopyProgram,
        E::PartProgram,
        E::PartOldProgram,
        E::PartIcon,
        E::PartIconFolder,
        E::PartMenuEntry,
        E::PartMenuEntryFolder,
        E::PartAutostartEntry,
        E::PartAutostartFolder,
        E::PartAutostart,
        E::PartLaunchAgent,
        E::PartLaunchAgentFolder,
        E::PartStartMenuEntry,
        E::PartCopyPlaceholders,
        E::PartNotificationName,
        E::PartNotificationIcon,
        E::PartRunningFloe,
        E::PartHelper,
        E::PartReceivedFiles,
        E::PartSettings,
        E::PartPermissions,
        E::PartLog,
        E::PartLocks,
        E::InstMake,
        E::InstRemove,
        E::InstNoProgram,
        E::InstAskQuit,
        E::InstDidNotQuit,
        E::InstSpawn,
        E::InstEndedAtOnce,
        E::InstElevated,
        E::InstUnsupported,
        E::InstRegFailed,
        E::InstFirewall,
        E::InstMacFirewall,
        E::InstTool,
        E::InstAt,
        E::InstNotZip,
        E::InstZip64,
        E::InstZipEmpty,
        E::InstZipBroken,
        E::InstZipShort,
        E::InstZipOutside,
        E::InstZipLink,
        E::InstNoAppProgram,
        E::InstDownloadLink,
        E::InstNoRole,
        E::InstNotSetUp,
        E::UpdNoRelease,
        E::UpdNoAppRelease,
        E::UpdGet,
        E::UpdRead,
        E::UpdTooLarge,
        E::UpdNoTag,
        E::UpdNoAsset,
        E::UpdNoSig,
        E::UpdBadSig,
        E::UpdVersion,
        E::UpdManaged,
        E::UpdSystemPackages,
        E::UpdAurHelper,
        E::UpdOr,
        E::UpdPackage,
        E::UpdNoPkexec,
        E::UpdCancelled,
        E::UpdNotAuthorized,
        E::UpdPackageFailed,
        E::UpdNoSum,
        E::UpdSumDiffers,
        E::UpdChanged,
        E::UpdReplace,
        E::UpdNotRelease,
        E::SumsNotUtf8,
        E::SumsNoLine,
        E::SumsLines,
        E::SumsNotFirst,
        E::SumsBadLine,
        E::SumsNotVersion,
        E::SumsTagNotVersion,
        E::SumsDiffers,
        E::ReasonCopiesAtOnce,
        E::ReasonEntriesAtOnce,
        E::ReasonNamesAtOnce,
        E::ReasonAdminInFront,
        E::ReasonNothingToSend,
        E::NameEmpty,
        E::NameTooLong,
        E::NameChar,
        E::NameAbsolute,
        E::NameEmptyPart,
        E::NamePartTooLong,
        E::NamePartNotAllowed,
        E::NameDevice,
        E::FaultTooManyEntries,
        E::FaultFolderWithSize,
        E::FaultTwice,
        E::FaultBeforeFolder,
        E::FaultSizeOverflow,
        E::FaultTooDeep,
        E::FaultListing,
        E::FaultMaking,
        E::FaultFreeSpace,
        E::FaultCreating,
        E::FaultWriting,
        E::FaultNoSource,
        E::FaultOpen,
        E::FaultRead,
        E::FaultShorter,
        E::FaultAfterLast,
        E::FaultOutOfOrder,
        E::FaultPastFile,
        E::FaultPastTotal,
        E::FaultNoFile,
        E::FaultEndedShort,
        E::FaultSaid,
        E::NeedsAccess,
        E::NeedsAccessInput,
        E::NoSettingsWindow,
        E::NoInfoWindow,
        E::NoOpenGl,
        E::SetUpInFile,
        E::PortForbidden,
        E::NoCodeMade,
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
            E::BadTheme => [
                "theme: {a} is not system, light or dark",
                "theme 값은 system, light, dark 중 하나여야 합니다: {a}",
                "theme は system、light、dark のいずれかにしてください: {a}",
                "theme 必须是 system、light 或 dark，而不是 {a}",
                "theme 必須是 system、light 或 dark，而不是 {a}",
                "theme: {a} ist keiner von system, light, dark",
                "theme : {a} n'est ni system, ni light, ni dark",
                "theme: {a} no es system, light ni dark",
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
            E::BadSecureDesktop => [
                "secure_desktop: {a} is not on or off",
                "secure_desktop 값은 on 또는 off 여야 합니다: {a}",
                "secure_desktop は on か off にしてください: {a}",
                "secure_desktop 必须是 on 或 off，而不是 {a}",
                "secure_desktop 必須是 on 或 off，而不是 {a}",
                "secure_desktop: {a} ist weder on noch off",
                "secure_desktop : {a} n'est ni on ni off",
                "secure_desktop: {a} no es on ni off",
            ],
            E::BadCross => [
                "cross: {a} is not free, held or hotkey",
                "cross 값은 free, held, hotkey 중 하나여야 합니다: {a}",
                "cross は free、held、hotkey のどれかにしてください: {a}",
                "cross 必须是 free、held 或 hotkey，而不是 {a}",
                "cross 必須是 free、held 或 hotkey，而不是 {a}",
                "cross: {a} ist keiner von free, held, hotkey",
                "cross : {a} n'est ni free, ni held, ni hotkey",
                "cross: {a} no es free, held ni hotkey",
            ],
            E::BadCrossKeys => [
                "cross_keys: {a} is not a key combination such as ctrl or ctrl+shift",
                "cross_keys 값은 ctrl, ctrl+shift 같은 키 조합이어야 합니다: {a}",
                "cross_keys は ctrl や ctrl+shift のようなキーの組み合わせにしてください: {a}",
                "cross_keys 必须是 ctrl、ctrl+shift 这样的组合键，而不是 {a}",
                "cross_keys 必須是 ctrl、ctrl+shift 這樣的組合鍵，而不是 {a}",
                "cross_keys: {a} ist keine Tastenkombination wie ctrl oder ctrl+shift",
                "cross_keys : {a} n'est pas une combinaison de touches comme ctrl ou ctrl+shift",
                "cross_keys: {a} no es una combinación de teclas como ctrl o ctrl+shift",
            ],
            E::BadHotkey => [
                "next_screen_hotkey: {a} is not off or a hotkey such as ctrl+alt+n",
                "next_screen_hotkey 값은 off 또는 ctrl+alt+n 같은 핫키여야 합니다: {a}",
                "next_screen_hotkey は off か ctrl+alt+n のようなホットキーにしてください: {a}",
                "next_screen_hotkey 必须是 off 或 ctrl+alt+n 这样的快捷键，而不是 {a}",
                "next_screen_hotkey 必須是 off 或 ctrl+alt+n 這樣的快速鍵，而不是 {a}",
                "next_screen_hotkey: {a} ist weder off noch ein Tastenkürzel wie ctrl+alt+n",
                "next_screen_hotkey : {a} n'est ni off ni un raccourci comme ctrl+alt+n",
                "next_screen_hotkey: {a} no es off ni un atajo como ctrl+alt+n",
            ],
            E::NotOnOff => [
                "{a} is not on or off",
                "on 또는 off 여야 합니다: {a}",
                "on か off にしてください: {a}",
                "必须是 on 或 off，而不是 {a}",
                "必須是 on 或 off，而不是 {a}",
                "{a} ist weder on noch off",
                "{a} n'est ni on ni off",
                "{a} no es on ni off",
            ],
            E::NotAnEvery => [
                "{a} is not a time such as 6h, 1d or 1w",
                "6h, 1d, 1w 같은 시간이어야 합니다: {a}",
                "6h、1d、1w のような時間にしてください: {a}",
                "必须是 6h、1d、1w 这样的时间，而不是 {a}",
                "必須是 6h、1d、1w 這樣的時間，而不是 {a}",
                "{a} ist keine Zeit wie 6h, 1d oder 1w",
                "{a} n'est pas une durée comme 6h, 1d ou 1w",
                "{a} no es un tiempo como 6h, 1d o 1w",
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
            E::BadProfileName => [
                "profile name {a}: at most {b} characters, without '.', '#', '=' or a space at either end",
                "프로필 이름 {a}: {b}자까지 쓰고 '.', '#', '=' 과 앞뒤 공백은 넣을 수 없습니다",
                "プロファイル名 {a}: {b} 文字まで。'.'、'#'、'=' と前後の空白は使えません",
                "方案名称 {a}：最多 {b} 个字符，不能含 '.'、'#'、'='，首尾不能有空格",
                "方案名稱 {a}：最多 {b} 個字元，不能含 '.'、'#'、'='，首尾不能有空格",
                "Profilname {a}: höchstens {b} Zeichen, ohne '.', '#', '=' und ohne Leerzeichen am Anfang oder Ende",
                "nom de profil {a} : {b} caractères au plus, sans '.', '#', '=' ni espace au début ou à la fin",
                "nombre de perfil {a}: {b} caracteres como mucho, sin '.', '#', '=' ni espacios al principio o al final",
            ],
            E::NoEquals => [
                "expected `key = value`, but {a} has no `=` after it",
                "{a} 뒤에 `=` 가 없습니다. `key = value` 형식으로 쓰세요",
                "{a} の後に `=` がありません。`key = value` の形式で書いてください",
                "{a} 后面缺少 `=`，应写成 `key = value`",
                "{a} 後面缺少 `=`，應寫成 `key = value`",
                "nach {a} fehlt `=`, erwartet `key = value`",
                "il manque `=` après {a}, attendu `key = value`",
                "falta `=` después de {a}, se esperaba `key = value`",
            ],
            E::NotAPair => [
                "expected `key = value`",
                "`key = value` 형식이 아닙니다",
                "`key = value` の形式ではありません",
                "应写成 `key = value`",
                "應寫成 `key = value`",
                "`key = value` erwartet",
                "`key = value` attendu",
                "se esperaba `key = value`",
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
                "align, offset, server_monitor and split need --side{a}",
                "align, offset, server_monitor, split 를 쓰려면 --side 값이 필요합니다{a}",
                "align、offset、server_monitor、split には --side が必要です{a}",
                "align、offset、server_monitor 和 split 需要 --side{a}",
                "align、offset、server_monitor 和 split 需要 --side{a}",
                "align, offset, server_monitor und split brauchen --side{a}",
                "align, offset, server_monitor et split nécessitent --side{a}",
                "align, offset, server_monitor y split necesitan --side{a}",
            ],
            E::BadSplit => [
                "split {a} is not a number from 1 to {b}",
                "split 값 {a} 는 1부터 {b} 사이의 숫자가 아닙니다",
                "split の {a} は 1 から {b} までの数ではありません",
                "split 的值 {a} 不是 1 到 {b} 之间的数字",
                "split 的值 {a} 不是 1 到 {b} 之間的數字",
                "split {a} ist keine Zahl von 1 bis {b}",
                "split {a} n'est pas un nombre de 1 à {b}",
                "split {a} no es un número del 1 al {b}",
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
            E::PlanSplitOf => [
                "split is only for a client next to the server",
                "split 는 서버 바로 옆 클라이언트에만 쓸 수 있습니다",
                "split はサーバーの隣のクライアントにだけ使えます",
                "split 只用于紧挨服务器的客户端",
                "split 只用於緊鄰伺服器的用戶端",
                "split gilt nur für einen Client neben dem Server",
                "split ne vaut que pour un client à côté du serveur",
                "split solo sirve para un cliente junto al servidor",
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
                "The server is required: HOST or HOST:PORT",
                "서버 주소를 넣으세요(HOST 또는 HOST:PORT)",
                "サーバーのアドレスを入力してください(HOST または HOST:PORT)",
                "请填写服务器地址(HOST 或 HOST:PORT)",
                "請填寫伺服器位址(HOST 或 HOST:PORT)",
                "Server angeben: HOST oder HOST:PORT des Servers",
                "indiquez le serveur : son HOST ou HOST:PORT",
                "indique el servidor: su HOST o HOST:PORT",
            ],
            E::BadServer => [
                "{a} is not a whole server address: an IP address with all its parts, or a host name, and :PORT (1-65535) if any; not saved",
                "완전한 서버 주소가 아니라 저장하지 않았습니다: {a} (IP 주소 전체 또는 호스트 이름, 포트를 붙이면 :1-65535)",
                "完全なサーバーアドレスではないため保存していません: {a}(IP アドレス全体またはホスト名、ポートを付けるなら :1-65535)",
                "{a} 不是完整的服务器地址,未保存(完整的 IP 地址或主机名,带端口时为 :1-65535)",
                "{a} 不是完整的伺服器位址,未儲存(完整的 IP 位址或主機名稱,帶連接埠時為 :1-65535)",
                "{a} ist keine vollständige Serveradresse und wurde nicht gespeichert (ganze IP-Adresse oder Hostname, Port ggf. :1-65535)",
                "{a} n'est pas une adresse de serveur complète : non enregistrée (adresse IP entière ou nom d'hôte, port éventuel :1-65535)",
                "{a} no es una dirección de servidor completa: no se guardó (dirección IP entera o nombre de host, puerto si lo hay :1-65535)",
            ],
            E::NotAPort => [
                "Port: {a} is not a port (1-65535)",
                "포트 번호가 아닙니다(1-65535): {a}",
                "ポート番号ではありません(1-65535): {a}",
                "{a} 不是端口号(1-65535)",
                "{a} 不是連接埠號碼(1-65535)",
                "{a} ist kein Port (1-65535)",
                "{a} n'est pas un port (1-65535)",
                "{a} no es un puerto (1-65535)",
            ],
            E::NoScreen => [
                "Screens: add a client screen",
                "클라이언트 화면을 하나 추가하세요",
                "クライアントの画面を追加してください",
                "请添加一个客户端屏幕",
                "請新增一個用戶端螢幕",
                "einen Client-Bildschirm hinzufügen",
                "ajoutez un écran client",
                "añada una pantalla de cliente",
            ],
            E::Layout => [
                "Screens: {a}",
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
                "The input helper is for Windows",
                "입력 도우미는 Windows 전용입니다",
                "入力ヘルパーは Windows 専用です",
                "输入助手仅适用于 Windows",
                "輸入助手僅適用於 Windows",
                "Den Eingabehelfer gibt es nur unter Windows",
                "L'assistant de saisie est réservé à Windows",
                "El asistente de entrada es solo para Windows",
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
            E::HelperNotInstalled => [
                "The input helper is not installed",
                "입력 도우미가 설치되어 있지 않습니다",
                "入力ヘルパーがインストールされていません",
                "未安装输入助手",
                "未安裝輸入助手",
                "Der Eingabehelfer ist nicht installiert",
                "L'assistant de saisie n'est pas installé",
                "El asistente de entrada no está instalado",
            ],
            E::HelperNotReleased => [
                "Floe's program file is not the one released, so the input helper was not changed. Download Floe again and install it",
                "Floe 프로그램 파일이 배포된 것과 달라 입력 도우미를 바꾸지 않았습니다. Floe를 다시 내려받아 설치하세요",
                "Floe のプログラムファイルが配布されたものと異なるため、入力ヘルパーは変更していません。Floe をもう一度ダウンロードしてインストールしてください",
                "Floe 的程序文件与发布的不一致，因此没有更改输入助手。请重新下载并安装 Floe",
                "Floe 的程式檔案與發佈的不一致，因此沒有更改輸入助手。請重新下載並安裝 Floe",
                "Die Programmdatei von Floe ist nicht die veröffentlichte, daher blieb der Eingabehelfer unverändert. Floe neu herunterladen und installieren",
                "Le fichier du programme Floe n'est pas celui publié : l'assistant de saisie n'a pas été modifié. Téléchargez Floe à nouveau et installez-le",
                "El archivo del programa Floe no es el publicado, así que no se cambió el asistente de entrada. Descargue Floe de nuevo e instálelo",
            ],
            E::HelperBadFolder => [
                "{a} is missing, in use, or was not made by an administrator, so the input helper does not use it: turn the helper off and on again to make it anew",
                "입력 도우미가 {a} 폴더를 쓸 수 없습니다. 폴더가 없거나, 사용 중이거나, 관리자가 만든 것이 아닙니다. 도우미를 껐다 다시 켜면 폴더를 새로 만듭니다",
                "入力ヘルパーは {a} を使えません。フォルダーがないか、使用中か、管理者が作成したものではありません。ヘルパーをオフにしてからオンにすると、作り直します",
                "输入助手无法使用 {a}：该文件夹不存在、正在使用，或不是由管理员创建的；关闭再打开输入助手即可重新创建",
                "輸入助手無法使用 {a}：該資料夾不存在、正在使用，或不是由管理員建立的；關閉再開啟輸入助手即可重新建立",
                "Der Eingabehelfer kann {a} nicht verwenden: Der Ordner fehlt, wird gerade benutzt oder wurde nicht von einem Administrator angelegt. Den Helfer aus- und wieder einschalten, um ihn neu anzulegen",
                "L'assistant de saisie ne peut pas utiliser {a} : le dossier est absent, en cours d'utilisation ou n'a pas été créé par un administrateur ; désactivez puis réactivez l'assistant pour le recréer",
                "El asistente de entrada no puede usar {a}: la carpeta no existe, está en uso o no la creó un administrador; desactive y vuelva a activar el asistente para crearla de nuevo",
            ],
            E::HelperFirewall => [
                "The input helper runs, but Windows Firewall was not told to let it take the mouse's movements (UDP), so the cursor may not move here: turn the helper off and on again to try once more",
                "입력 도우미는 실행 중이지만 Windows 방화벽에 마우스 움직임(UDP)을 받도록 허용하지 못해 이 컴퓨터에서 커서가 움직이지 않을 수 있습니다. 도우미를 껐다 다시 켜면 한 번 더 시도합니다",
                "入力ヘルパーは動いていますが、Windows ファイアウォールでマウスの動き(UDP)の受信を許可できなかったため、このコンピューターではカーソルが動かないことがあります。ヘルパーをオフにしてからオンにすると、もう一度試します",
                "输入助手正在运行，但未能让 Windows 防火墙放行鼠标移动(UDP)，因此本机的光标可能不动；关闭再打开输入助手即可重试",
                "輸入助手正在執行，但未能讓 Windows 防火牆放行滑鼠移動(UDP)，因此本機的游標可能不動；關閉再開啟輸入助手即可重試",
                "Der Eingabehelfer läuft, aber die Windows-Firewall lässt die Mausbewegungen (UDP) nicht zu ihm durch, daher bewegt sich der Mauszeiger hier vielleicht nicht: den Helfer aus- und wieder einschalten, um es noch einmal zu versuchen",
                "L'assistant de saisie fonctionne, mais le pare-feu Windows n'a pas été autorisé à lui laisser passer les mouvements de la souris (UDP) : le curseur risque de ne pas bouger ici ; désactivez puis réactivez l'assistant pour réessayer",
                "El asistente de entrada funciona, pero no se pudo permitir en el Firewall de Windows que reciba los movimientos del ratón (UDP), así que el cursor puede no moverse aquí: desactive y vuelva a activar el asistente para intentarlo de nuevo",
            ],
            E::MacFirewallBlocksAll => [
                "The macOS firewall blocks all incoming connections, so clients cannot connect: turn off \"Block all incoming connections\" in System Settings > Network > Firewall > Options",
                "macOS 방화벽이 들어오는 연결을 모두 막고 있어 클라이언트가 연결할 수 없습니다. 시스템 설정 > 네트워크 > 방화벽 > 옵션에서 \"들어오는 연결 모두 차단\"을 끄세요",
                "macOS のファイアウォールが外部からの接続をすべてブロックしているため、クライアントは接続できません。システム設定 > ネットワーク > ファイアウォール > オプションで「外部からの接続をすべてブロック」をオフにしてください",
                "macOS 防火墙阻止了所有传入连接，客户端无法连接：请在“系统设置 > 网络 > 防火墙 > 选项”中关闭“阻止所有传入连接”",
                "macOS 防火牆阻擋了所有傳入連線，用戶端無法連線：請在「系統設定 > 網路 > 防火牆 > 選項」中關閉「阻擋所有傳入連線」",
                "Die macOS-Firewall blockiert alle eingehenden Verbindungen, daher können sich Clients nicht verbinden: unter Systemeinstellungen > Netzwerk > Firewall > Optionen \"Alle eingehenden Verbindungen blockieren\" ausschalten",
                "Le coupe-feu de macOS bloque toutes les connexions entrantes, les clients ne peuvent donc pas se connecter : désactivez « Bloquer toutes les connexions entrantes » dans Réglages Système > Réseau > Coupe-feu > Options",
                "El firewall de macOS bloquea todas las conexiones entrantes, así que los clientes no pueden conectarse: desactive \"Bloquear todas las conexiones entrantes\" en Ajustes del Sistema > Red > Firewall > Opciones",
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
                "Name {a}: use letters, digits, '-', '_' or '.'",
                "이름 {a}: 글자, 숫자, '-', '_', '.' 만 쓸 수 있습니다",
                "名前 {a}: 文字、数字、'-'、'_'、'.' だけが使えます",
                "名称 {a}：只能使用文字、数字、'-'、'_' 和 '.'",
                "名稱 {a}：只能使用文字、數字、'-'、'_' 和 '.'",
                "Name {a}: nur Buchstaben, Ziffern, '-', '_' und '.'",
                "nom {a} : utilisez des lettres, des chiffres, '-', '_' et '.'",
                "nombre {a}: use letras, dígitos, '-', '_' y '.'",
            ],
            E::ClientNameLong => [
                "Name {a}: use up to {b} letters, digits, '-', '_' or '.'",
                "이름 {a}: 글자, 숫자, '-', '_', '.' 로 {b}자까지 쓸 수 있습니다",
                "名前 {a}: 文字、数字、'-'、'_'、'.' で {b} 文字まで使えます",
                "名称 {a}：最多 {b} 个字符，只能使用文字、数字、'-'、'_' 和 '.'",
                "名稱 {a}：最多 {b} 個字元，只能使用文字、數字、'-'、'_' 和 '.'",
                "Name {a}: höchstens {b} Buchstaben, Ziffern, '-', '_' oder '.'",
                "nom {a} : {b} lettres, chiffres, '-', '_' ou '.' au plus",
                "nombre {a}: hasta {b} letras, dígitos, '-', '_' o '.'",
            ],
            E::PartCopyProgram => [
                "copying the program",
                "프로그램 복사",
                "プログラムのコピー",
                "复制程序",
                "複製程式",
                "Kopie des Programms",
                "la copie du programme",
                "la copia del programa",
            ],
            E::PartProgram => [
                "program",
                "프로그램",
                "プログラム",
                "程序",
                "程式",
                "Programm",
                "le programme",
                "el programa",
            ],
            E::PartOldProgram => [
                "program of Floe 0.1",
                "Floe 0.1 의 프로그램",
                "Floe 0.1 のプログラム",
                "Floe 0.1 的程序",
                "Floe 0.1 的程式",
                "Programm von Floe 0.1",
                "le programme de Floe 0.1",
                "el programa de Floe 0.1",
            ],
            E::PartIcon => [
                "icon",
                "아이콘",
                "アイコン",
                "图标",
                "圖示",
                "Symbol",
                "l'icône",
                "el icono",
            ],
            E::PartIconFolder => [
                "icon folder",
                "아이콘 폴더",
                "アイコンのフォルダー",
                "图标文件夹",
                "圖示資料夾",
                "Symbolordner",
                "le dossier de l'icône",
                "la carpeta del icono",
            ],
            E::PartMenuEntry => [
                "menu entry",
                "메뉴 항목",
                "メニュー項目",
                "菜单项",
                "選單項目",
                "Menüeintrag",
                "l'entrée de menu",
                "la entrada de menú",
            ],
            E::PartMenuEntryFolder => [
                "menu entry folder",
                "메뉴 항목 폴더",
                "メニュー項目のフォルダー",
                "菜单项文件夹",
                "選單項目資料夾",
                "Ordner des Menüeintrags",
                "le dossier de l'entrée de menu",
                "la carpeta de la entrada de menú",
            ],
            E::PartAutostartEntry => [
                "autostart entry",
                "자동 시작 항목",
                "自動起動の項目",
                "自动启动项",
                "自動啟動項目",
                "Autostart-Eintrag",
                "l'entrée de démarrage automatique",
                "la entrada de inicio automático",
            ],
            E::PartAutostartFolder => [
                "autostart folder",
                "자동 시작 폴더",
                "自動起動のフォルダー",
                "自动启动文件夹",
                "自動啟動資料夾",
                "Autostart-Ordner",
                "le dossier de démarrage automatique",
                "la carpeta de inicio automático",
            ],
            E::PartAutostart => [
                "autostart",
                "자동 시작",
                "自動起動",
                "自动启动",
                "自動啟動",
                "Autostart",
                "le démarrage automatique",
                "el inicio automático",
            ],
            E::PartLaunchAgent => [
                "launch agent",
                "실행 에이전트(launch agent)",
                "起動エージェント(launch agent)",
                "启动代理(launch agent)",
                "啟動代理(launch agent)",
                "Launch-Agent",
                "l'agent de lancement",
                "el agente de inicio",
            ],
            E::PartLaunchAgentFolder => [
                "launch agent folder",
                "실행 에이전트 폴더",
                "起動エージェントのフォルダー",
                "启动代理文件夹",
                "啟動代理資料夾",
                "Ordner des Launch-Agents",
                "le dossier de l'agent de lancement",
                "la carpeta del agente de inicio",
            ],
            E::PartStartMenuEntry => [
                "Start menu entry",
                "시작 메뉴 항목",
                "スタートメニューの項目",
                "开始菜单项",
                "開始功能表項目",
                "Startmenüeintrag",
                "l'entrée du menu Démarrer",
                "la entrada del menú Inicio",
            ],
            E::PartCopyPlaceholders => [
                "copy placeholders",
                "복사 자리 표시 파일",
                "コピーのプレースホルダー",
                "复制占位文件",
                "複製預留位置檔案",
                "Platzhalter der Kopien",
                "les fichiers de substitution des copies",
                "los marcadores de las copias",
            ],
            E::PartNotificationName => [
                "notification name",
                "알림 이름",
                "通知の名前",
                "通知名称",
                "通知名稱",
                "Name der Mitteilungen",
                "le nom des notifications",
                "el nombre de las notificaciones",
            ],
            E::PartNotificationIcon => [
                "notification icon",
                "알림 아이콘",
                "通知のアイコン",
                "通知图标",
                "通知圖示",
                "Symbol der Mitteilungen",
                "l'icône des notifications",
                "el icono de las notificaciones",
            ],
            E::PartRunningFloe => [
                "running Floe",
                "실행 중인 Floe",
                "実行中の Floe",
                "正在运行的 Floe",
                "正在執行的 Floe",
                "laufendes Floe",
                "Floe en cours d'exécution",
                "Floe en ejecución",
            ],
            E::PartHelper => [
                "Floe input helper",
                "Floe 입력 도우미",
                "Floe 入力ヘルパー",
                "Floe 输入助手",
                "Floe 輸入助手",
                "Floe-Eingabehelfer",
                "l'assistant de saisie Floe",
                "el asistente de entrada de Floe",
            ],
            E::PartReceivedFiles => [
                "received files",
                "받은 파일",
                "受け取ったファイル",
                "收到的文件",
                "收到的檔案",
                "empfangene Dateien",
                "les fichiers reçus",
                "los archivos recibidos",
            ],
            E::PartSettings => [
                "settings",
                "설정",
                "設定",
                "设置",
                "設定",
                "Einstellungen",
                "les réglages",
                "los ajustes",
            ],
            E::PartPermissions => [
                "remembered permissions",
                "기억한 권한",
                "記憶した許可",
                "记住的权限",
                "記住的權限",
                "gemerkte Berechtigungen",
                "les autorisations mémorisées",
                "los permisos recordados",
            ],
            E::PartLog => [
                "log",
                "로그",
                "ログ",
                "日志",
                "日誌",
                "Protokoll",
                "le journal",
                "el registro",
            ],
            E::PartLocks => [
                "lock files",
                "잠금 파일",
                "ロックファイル",
                "锁文件",
                "鎖定檔",
                "Sperrdateien",
                "les fichiers de verrou",
                "los archivos de bloqueo",
            ],
            E::InstMake => [
                "{a}: {b}",
                "만들지 못함({a}): {b}",
                "{a}を作成できません: {b}",
                "无法创建{a}：{b}",
                "無法建立{a}：{b}",
                "{a} nicht angelegt: {b}",
                "impossible de créer {a} : {b}",
                "no se pudo crear {a}: {b}",
            ],
            E::InstRemove => [
                "{a}: {b}",
                "지우지 못함({a}): {b}",
                "{a}を削除できません: {b}",
                "无法删除{a}：{b}",
                "無法刪除{a}：{b}",
                "{a} nicht entfernt: {b}",
                "impossible de supprimer {a} : {b}",
                "no se pudo quitar {a}: {b}",
            ],
            E::InstNoProgram => [
                "{a}",
                "이 프로그램의 위치를 찾을 수 없습니다: {a}",
                "このプログラムの場所がわかりません: {a}",
                "找不到本程序的位置：{a}",
                "找不到本程式的位置：{a}",
                "Dieses Programm ist nicht auffindbar: {a}",
                "impossible de trouver ce programme : {a}",
                "no se encuentra este programa: {a}",
            ],
            E::InstAskQuit => [
                "cannot ask the running Floe to quit: {a}",
                "실행 중인 Floe 에 종료를 요청할 수 없습니다: {a}",
                "実行中の Floe に終了を求められません: {a}",
                "无法让正在运行的 Floe 退出：{a}",
                "無法讓正在執行的 Floe 結束：{a}",
                "das laufende Floe lässt sich nicht zum Beenden auffordern: {a}",
                "impossible de demander à Floe en cours d'exécution de quitter : {a}",
                "no se puede pedir al Floe en ejecución que se cierre: {a}",
            ],
            E::InstDidNotQuit => [
                "the running Floe did not quit (an older version?): quit it in its tray, then start Floe again",
                "실행 중인 Floe 가 종료되지 않았습니다(이전 버전인가요?). 트레이에서 종료한 뒤 Floe 를 다시 시작하세요",
                "実行中の Floe が終了しませんでした(古いバージョン?)。トレイから終了してから Floe をもう一度起動してください",
                "正在运行的 Floe 没有退出(是旧版本吗？)：请在托盘中退出它，再重新启动 Floe",
                "正在執行的 Floe 沒有結束(是舊版本嗎？)：請在系統匣中結束它，再重新啟動 Floe",
                "das laufende Floe hat sich nicht beendet (eine ältere Version?): im Tray beenden, dann Floe neu starten",
                "Floe en cours d'exécution n'a pas quitté (une version plus ancienne ?) : quittez-le depuis la zone de notification, puis relancez Floe",
                "el Floe en ejecución no se cerró (¿una versión anterior?): ciérrelo desde la bandeja y vuelva a iniciar Floe",
            ],
            E::InstSpawn => [
                "{a}: {b}",
                "프로그램을 시작할 수 없습니다({a}): {b}",
                "プログラムを起動できません({a}): {b}",
                "无法启动程序({a})：{b}",
                "無法啟動程式({a})：{b}",
                "Programm {a} lässt sich nicht starten: {b}",
                "impossible de lancer le programme {a} : {b}",
                "no se puede iniciar el programa {a}: {b}",
            ],
            E::InstEndedAtOnce => [
                "it ended at once ({a}); see {b}",
                "곧바로 종료되었습니다({a}). 이유는 {b} 에 있습니다",
                "すぐに終了しました({a})。{b} を確認してください",
                "立即退出了({a})；请查看 {b}",
                "立即結束了({a})；請查看 {b}",
                "es hat sich sofort beendet ({a}); siehe {b}",
                "il s'est arrêté aussitôt ({a}) ; voir {b}",
                "terminó enseguida ({a}); vea {b}",
            ],
            E::InstElevated => [
                "this runs as administrator, and Floe started from here would too: \
                 start Floe from the Start menu, or it starts at the next login",
                "관리자 권한으로 실행 중이라 여기서 시작하면 Floe 도 관리자 권한으로 실행됩니다. \
                 시작 메뉴에서 Floe 를 시작하세요. 다음 로그인 때에는 저절로 시작됩니다",
                "管理者として実行中のため、ここから起動すると Floe も管理者として動きます。\
                 スタートメニューから Floe を起動してください。次回のログイン時には自動で起動します",
                "当前以管理员身份运行，从这里启动的 Floe 也会以管理员身份运行。\
                 请从开始菜单启动 Floe；下次登录时它会自动启动",
                "目前以系統管理員身分執行，從這裡啟動的 Floe 也會以系統管理員身分執行。\
                 請從開始功能表啟動 Floe；下次登入時它會自動啟動",
                "dies läuft als Administrator, und ein von hier gestartetes Floe täte es auch: \
                 starten Sie Floe über das Startmenü, sonst startet es beim nächsten Anmelden",
                "ceci s'exécute en administrateur, et Floe lancé d'ici le serait aussi : \
                 lancez Floe depuis le menu Démarrer, sinon il démarre à la prochaine ouverture de session",
                "esto se ejecuta como administrador, y Floe iniciado desde aquí también lo haría: \
                 inicie Floe desde el menú Inicio, o se iniciará al próximo inicio de sesión",
            ],
            E::InstUnsupported => [
                "not available on this system yet",
                "이 시스템에서는 아직 쓸 수 없습니다",
                "このシステムではまだ使えません",
                "此系统暂不支持",
                "此系統暫不支援",
                "auf diesem System noch nicht verfügbar",
                "pas encore disponible sur ce système",
                "aún no disponible en este sistema",
            ],
            E::InstRegFailed => [
                "autostart: reg failed",
                "자동 시작: reg 명령이 실패했습니다",
                "自動起動: reg コマンドが失敗しました",
                "自动启动：reg 命令失败",
                "自動啟動：reg 命令失敗",
                "Autostart: reg ist fehlgeschlagen",
                "démarrage automatique : reg a échoué",
                "inicio automático: reg falló",
            ],
            E::InstFirewall => [
                "installed at {a}, but the firewall was not allowed (UAC cancelled?): clients cannot connect until it is; install again to ask once more",
                "{a} 에 설치했지만 방화벽을 허용하지 못했습니다(UAC 를 취소했나요?). 허용할 때까지 클라이언트가 연결할 수 없습니다. 다시 설치하면 한 번 더 묻습니다",
                "{a} にインストールしましたが、ファイアウォールが許可されませんでした(UAC を取り消しましたか?)。許可されるまでクライアントは接続できません。もう一度インストールすると再度確認します",
                "已安装到 {a}，但防火墙未放行(取消了 UAC？)：放行前客户端无法连接；再次安装可重新询问",
                "已安裝到 {a}，但防火牆未放行(取消了 UAC？)：放行前用戶端無法連線；再次安裝可重新詢問",
                "installiert in {a}, aber die Firewall wurde nicht freigegeben (UAC abgebrochen?): Clients können sich erst danach verbinden; erneut installieren, um noch einmal zu fragen",
                "installé dans {a}, mais le pare-feu n'a pas été autorisé (UAC annulé ?) : les clients ne peuvent pas se connecter avant ; réinstallez pour redemander",
                "instalado en {a}, pero no se permitió el cortafuegos (¿se canceló UAC?): los clientes no pueden conectarse hasta entonces; instale de nuevo para volver a preguntar",
            ],
            E::InstMacFirewall => [
                "installed at {a}, but the macOS firewall was not told to let Floe in (administrator password not given?): clients cannot connect until it is; install again to ask once more",
                "{a} 에 설치했지만 macOS 방화벽에 Floe 를 허용하지 못했습니다(관리자 암호를 입력하지 않았나요?). 허용할 때까지 클라이언트가 연결할 수 없습니다. 다시 설치하면 한 번 더 묻습니다",
                "{a} にインストールしましたが、macOS のファイアウォールで Floe を許可できませんでした(管理者パスワードを入力しませんでしたか?)。許可されるまでクライアントは接続できません。もう一度インストールすると再度確認します",
                "已安装到 {a}，但未能让 macOS 防火墙放行 Floe(没有输入管理员密码？)：放行前客户端无法连接；再次安装可重新询问",
                "已安裝到 {a}，但未能讓 macOS 防火牆放行 Floe(沒有輸入管理員密碼？)：放行前用戶端無法連線；再次安裝可重新詢問",
                "installiert in {a}, aber die macOS-Firewall wurde nicht angewiesen, Floe durchzulassen (Administratorpasswort nicht eingegeben?): Clients können sich erst danach verbinden; erneut installieren, um noch einmal zu fragen",
                "installé dans {a}, mais le coupe-feu de macOS n'a pas été autorisé à laisser passer Floe (mot de passe administrateur non saisi ?) : les clients ne peuvent pas se connecter avant ; réinstallez pour redemander",
                "instalado en {a}, pero no se pudo permitir Floe en el firewall de macOS (¿no se escribió la contraseña de administrador?): los clientes no pueden conectarse hasta entonces; instale de nuevo para volver a preguntar",
            ],
            E::InstTool => [
                "{a}: {b}",
                "{a} 명령이 실패했습니다: {b}",
                "{a} が失敗しました: {b}",
                "{a} 失败：{b}",
                "{a} 失敗：{b}",
                "{a} ist fehlgeschlagen: {b}",
                "{a} a échoué : {b}",
                "{a} falló: {b}",
            ],
            E::InstAt => [
                "{a}: {b}",
                "처리하지 못함({a}): {b}",
                "処理できません({a}): {b}",
                "无法处理 {a}：{b}",
                "無法處理 {a}：{b}",
                "{a} ließ sich nicht bearbeiten: {b}",
                "impossible de traiter {a} : {b}",
                "no se pudo tratar {a}: {b}",
            ],
            E::InstNotZip => [
                "not a zip",
                "zip 파일이 아닙니다",
                "zip ファイルではありません",
                "不是 zip 文件",
                "不是 zip 檔案",
                "keine ZIP-Datei",
                "ce n'est pas un zip",
                "no es un zip",
            ],
            E::InstZip64 => [
                "a zip64 archive is not taken",
                "zip64 압축 파일은 받지 않습니다",
                "zip64 アーカイブは受け付けません",
                "不接受 zip64 压缩包",
                "不接受 zip64 壓縮檔",
                "ein zip64-Archiv wird nicht angenommen",
                "une archive zip64 n'est pas acceptée",
                "no se acepta un archivo zip64",
            ],
            E::InstZipEmpty => [
                "the zip is empty",
                "zip 파일이 비어 있습니다",
                "zip が空です",
                "zip 是空的",
                "zip 是空的",
                "die ZIP-Datei ist leer",
                "le zip est vide",
                "el zip está vacío",
            ],
            E::InstZipBroken => [
                "the zip's central directory is broken",
                "zip 의 중앙 디렉터리가 깨졌습니다",
                "zip の中央ディレクトリが壊れています",
                "zip 的中央目录已损坏",
                "zip 的中央目錄已損壞",
                "das zentrale Verzeichnis der ZIP-Datei ist beschädigt",
                "le répertoire central du zip est abîmé",
                "el directorio central del zip está dañado",
            ],
            E::InstZipShort => [
                "the zip is cut short",
                "zip 파일이 중간에 잘렸습니다",
                "zip が途中で切れています",
                "zip 不完整",
                "zip 不完整",
                "die ZIP-Datei ist abgeschnitten",
                "le zip est tronqué",
                "el zip está cortado",
            ],
            E::InstZipOutside => [
                "the zip holds {a}, not in Floe.app",
                "zip 에 Floe.app 밖의 항목이 있습니다: {a}",
                "zip に Floe.app の外の項目があります: {a}",
                "zip 中有不在 Floe.app 里的 {a}",
                "zip 中有不在 Floe.app 裡的 {a}",
                "die ZIP-Datei enthält {a}, nicht in Floe.app",
                "le zip contient {a}, hors de Floe.app",
                "el zip contiene {a}, fuera de Floe.app",
            ],
            E::InstZipLink => [
                "the zip holds a link, {a}",
                "zip 에 링크가 있습니다: {a}",
                "zip にリンクがあります: {a}",
                "zip 中有链接 {a}",
                "zip 中有連結 {a}",
                "die ZIP-Datei enthält einen Link, {a}",
                "le zip contient un lien, {a}",
                "el zip contiene un enlace, {a}",
            ],
            E::InstNoAppProgram => [
                "the download has no Floe.app/Contents/MacOS/floe",
                "받은 파일에 Floe.app/Contents/MacOS/floe 가 없습니다",
                "ダウンロードしたものに Floe.app/Contents/MacOS/floe がありません",
                "下载内容中没有 Floe.app/Contents/MacOS/floe",
                "下載內容中沒有 Floe.app/Contents/MacOS/floe",
                "der Download enthält kein Floe.app/Contents/MacOS/floe",
                "le téléchargement ne contient pas Floe.app/Contents/MacOS/floe",
                "la descarga no contiene Floe.app/Contents/MacOS/floe",
            ],
            E::InstDownloadLink => [
                "the download holds a link, {a}",
                "받은 파일에 링크가 있습니다: {a}",
                "ダウンロードしたものにリンクがあります: {a}",
                "下载内容中有链接 {a}",
                "下載內容中有連結 {a}",
                "der Download enthält einen Link, {a}",
                "le téléchargement contient un lien, {a}",
                "la descarga contiene un enlace, {a}",
            ],
            E::InstNoRole => [
                "neither the command nor the settings file says server or client",
                "명령에도 설정 파일에도 server 인지 client 인지 적혀 있지 않습니다",
                "コマンドにも設定ファイルにも server か client かが書かれていません",
                "命令和设置文件都没有指明 server 还是 client",
                "命令和設定檔都沒有指明 server 還是 client",
                "weder der Befehl noch die Einstellungsdatei nennt server oder client",
                "ni la commande ni le fichier de réglages n'indiquent server ou client",
                "ni la orden ni el archivo de ajustes indican server o client",
            ],
            E::InstNotSetUp => [
                "the settings are not enough to run it yet: {a}. Set them in the settings \
                 window (`floe settings`) first",
                "아직 실행할 만큼 설정되지 않았습니다: {a}. 설정 창(`floe settings`)에서 먼저 \
                 설정하세요",
                "まだ実行に必要な設定がそろっていません: {a}。先に設定ウィンドウ \
                 (`floe settings`) で設定してください",
                "设置还不足以运行：{a}。请先在设置窗口(`floe settings`)中完成设置",
                "設定還不足以執行：{a}。請先在設定視窗(`floe settings`)中完成設定",
                "die Einstellungen reichen noch nicht zum Starten: {a}. Zuerst im \
                 Einstellungsfenster (`floe settings`) einrichten",
                "les réglages ne suffisent pas encore pour le lancer : {a}. Complétez-les \
                 d'abord dans la fenêtre des réglages (`floe settings`)",
                "los ajustes aún no bastan para iniciarlo: {a}. Complételos primero en la \
                 ventana de ajustes (`floe settings`)",
            ],
            E::UpdNoRelease => [
                "no release for this system",
                "이 시스템용 릴리스가 없습니다",
                "このシステム向けのリリースがありません",
                "没有适用于此系统的版本",
                "沒有適用於此系統的版本",
                "kein Release für dieses System",
                "aucune version publiée pour ce système",
                "no hay versión para este sistema",
            ],
            E::UpdNoAppRelease => [
                "no Floe.app for this system",
                "이 시스템용 Floe.app 릴리스가 없습니다",
                "このシステム向けの Floe.app がありません",
                "没有适用于此系统的 Floe.app",
                "沒有適用於此系統的 Floe.app",
                "kein Floe.app für dieses System",
                "aucun Floe.app pour ce système",
                "no hay Floe.app para este sistema",
            ],
            E::UpdGet => [
                "cannot get {a}: {b}",
                "{a} 에서 받아 오지 못했습니다: {b}",
                "{a} を取得できません: {b}",
                "无法获取 {a}：{b}",
                "無法取得 {a}：{b}",
                "{a} lässt sich nicht abrufen: {b}",
                "impossible d'obtenir {a} : {b}",
                "no se puede obtener {a}: {b}",
            ],
            E::UpdRead => [
                "cannot read {a}: {b}",
                "{a} 에서 읽어 오지 못했습니다: {b}",
                "{a} を読み込めません: {b}",
                "无法读取 {a}：{b}",
                "無法讀取 {a}：{b}",
                "{a} lässt sich nicht lesen: {b}",
                "impossible de lire {a} : {b}",
                "no se puede leer {a}: {b}",
            ],
            E::UpdTooLarge => [
                "{a} is larger than {b} bytes",
                "{b} 바이트보다 큽니다: {a}",
                "{a} は {b} バイトを超えています",
                "{a} 超过 {b} 字节",
                "{a} 超過 {b} 位元組",
                "{a} ist größer als {b} Bytes",
                "{a} dépasse {b} octets",
                "{a} supera los {b} bytes",
            ],
            E::UpdNoTag => [
                "no tag in the latest release",
                "최신 릴리스에 태그가 없습니다",
                "最新のリリースにタグがありません",
                "最新版本没有标签",
                "最新版本沒有標籤",
                "das neueste Release hat kein Tag",
                "la dernière version n'a pas d'étiquette",
                "la última versión no tiene etiqueta",
            ],
            E::UpdNoAsset => [
                "release {a} has no {b} or SHA256SUMS",
                "릴리스 {a} 에 없는 파일이 있습니다: {b} 또는 SHA256SUMS",
                "リリース {a} に {b} か SHA256SUMS がありません",
                "版本 {a} 缺少 {b} 或 SHA256SUMS",
                "版本 {a} 缺少 {b} 或 SHA256SUMS",
                "Release {a} hat kein {b} oder kein SHA256SUMS",
                "la version {a} n'a pas {b} ou SHA256SUMS",
                "la versión {a} no tiene {b} o SHA256SUMS",
            ],
            E::UpdNoSig => [
                "release {a} has no SHA256SUMS.sig, so it cannot be checked and is not installed; download it by hand from {b}",
                "릴리스 {a} 에 SHA256SUMS.sig 가 없어 확인할 수 없으므로 설치하지 않습니다. {b} 에서 직접 내려받으세요",
                "リリース {a} に SHA256SUMS.sig がなく確認できないため、インストールしません。{b} から手動でダウンロードしてください",
                "版本 {a} 没有 SHA256SUMS.sig，无法校验，因此不安装；请从 {b} 手动下载",
                "版本 {a} 沒有 SHA256SUMS.sig，無法驗證，因此不安裝；請從 {b} 手動下載",
                "Release {a} hat keine SHA256SUMS.sig, lässt sich also nicht prüfen und wird nicht installiert; von Hand von {b} herunterladen",
                "la version {a} n'a pas de SHA256SUMS.sig : elle ne peut pas être vérifiée et n'est pas installée ; téléchargez-la à la main depuis {b}",
                "la versión {a} no tiene SHA256SUMS.sig, así que no se puede comprobar y no se instala; descárguela a mano desde {b}",
            ],
            E::UpdBadSig => [
                "the SHA256SUMS of release {a} is not signed by the release key: its SHA256SUMS.sig does not match it; not installed",
                "릴리스 {a} 의 SHA256SUMS 가 릴리스 키로 서명되지 않았습니다(SHA256SUMS.sig 가 맞지 않음). 설치하지 않습니다",
                "リリース {a} の SHA256SUMS はリリース鍵で署名されていません(SHA256SUMS.sig が一致しません)。インストールしません",
                "版本 {a} 的 SHA256SUMS 没有用发布密钥签名(SHA256SUMS.sig 不匹配)；不安装",
                "版本 {a} 的 SHA256SUMS 沒有用發佈金鑰簽署(SHA256SUMS.sig 不相符)；不安裝",
                "die SHA256SUMS von Release {a} sind nicht mit dem Release-Schlüssel signiert: ihre SHA256SUMS.sig passt nicht; nicht installiert",
                "le SHA256SUMS de la version {a} n'est pas signé par la clé des versions : son SHA256SUMS.sig ne correspond pas ; non installé",
                "el SHA256SUMS de la versión {a} no está firmado con la clave de versiones: su SHA256SUMS.sig no coincide; no se instala",
            ],
            E::UpdVersion => [
                "release {a}: {b}; not installed, download it by hand from {c}",
                "릴리스 {a}: {b}. 설치하지 않습니다. {c} 에서 직접 내려받으세요",
                "リリース {a}: {b}。インストールしません。{c} から手動でダウンロードしてください",
                "版本 {a}：{b}；不安装，请从 {c} 手动下载",
                "版本 {a}：{b}；不安裝，請從 {c} 手動下載",
                "Release {a}: {b}; nicht installiert, von Hand von {c} herunterladen",
                "version {a} : {b} ; non installée, téléchargez-la à la main depuis {c}",
                "versión {a}: {b}; no se instala, descárguela a mano desde {c}",
            ],
            E::UpdManaged => [
                "this Floe was installed with {a}: update it there ({b})",
                "이 Floe 는 {a}(으)로 설치했습니다. 그쪽에서 업데이트하세요({b})",
                "この Floe は {a} でインストールされています。そちらで更新してください({b})",
                "此 Floe 是通过 {a} 安装的：请在那里更新({b})",
                "此 Floe 是透過 {a} 安裝的：請在那裡更新({b})",
                "dieses Floe wurde mit {a} installiert: dort aktualisieren ({b})",
                "ce Floe a été installé avec {a} : mettez-le à jour par là ({b})",
                "este Floe se instaló con {a}: actualícelo allí ({b})",
            ],
            E::UpdSystemPackages => [
                "the system package manager",
                "시스템 패키지 관리자",
                "システムのパッケージマネージャー",
                "系统包管理器",
                "系統套件管理員",
                "der Paketverwaltung des Systems",
                "le gestionnaire de paquets du système",
                "el gestor de paquetes del sistema",
            ],
            E::UpdAurHelper => [
                "an AUR helper",
                "AUR 도우미",
                "AUR ヘルパー",
                "AUR 助手",
                "AUR 助手",
                "einem AUR-Helfer",
                "un assistant AUR",
                "un asistente de AUR",
            ],
            E::UpdPackage => [
                "{a}. Install it by hand: {b}; or download it from {c}",
                "{a}. 직접 설치하려면 다음 명령을 실행하세요: {b}. 또는 {c} 에서 내려받으세요",
                "{a}。手動でインストールするには次を実行してください: {b}。または {c} からダウンロードしてください",
                "{a}。请手动安装：{b}；或从 {c} 下载",
                "{a}。請手動安裝：{b}；或從 {c} 下載",
                "{a}. Von Hand installieren: {b}; oder von {c} herunterladen",
                "{a}. Installez-le à la main : {b} ; ou téléchargez-le depuis {c}",
                "{a}. Instálelo a mano: {b}; o descárguelo desde {c}",
            ],
            E::UpdNoPkexec => [
                "pkexec is not installed, so the password cannot be asked for",
                "pkexec 가 설치되어 있지 않아 비밀번호를 물을 수 없습니다",
                "pkexec がインストールされていないため、パスワードを求められません",
                "未安装 pkexec，无法请求输入密码",
                "未安裝 pkexec，無法要求輸入密碼",
                "pkexec ist nicht installiert, daher lässt sich das Passwort nicht abfragen",
                "pkexec n'est pas installé : le mot de passe ne peut pas être demandé",
                "pkexec no está instalado, así que no se puede pedir la contraseña",
            ],
            E::UpdCancelled => [
                "the password prompt was cancelled",
                "비밀번호 입력 창을 취소했습니다",
                "パスワードの入力をキャンセルしました",
                "已取消密码输入",
                "已取消密碼輸入",
                "die Passwortabfrage wurde abgebrochen",
                "la demande de mot de passe a été annulée",
                "se canceló la solicitud de contraseña",
            ],
            E::UpdNotAuthorized => [
                "not authorized: the password was wrong, or no password prompt can show here",
                "권한을 얻지 못했습니다. 비밀번호가 틀렸거나 이 세션에서 비밀번호 입력 창을 띄울 수 없습니다",
                "権限を得られませんでした。パスワードが違うか、ここではパスワード入力を表示できません",
                "未获授权：密码错误，或此处无法显示密码输入框",
                "未獲授權：密碼錯誤，或此處無法顯示密碼輸入框",
                "nicht berechtigt: das Passwort war falsch, oder hier kann keine Passwortabfrage erscheinen",
                "non autorisé : le mot de passe était faux, ou aucune demande de mot de passe ne peut s'afficher ici",
                "no autorizado: la contraseña era incorrecta o aquí no se puede mostrar la solicitud de contraseña",
            ],
            E::UpdPackageFailed => [
                "installing the package failed: {a}",
                "패키지를 설치하지 못했습니다: {a}",
                "パッケージをインストールできませんでした: {a}",
                "安装软件包失败：{a}",
                "安裝套件失敗：{a}",
                "das Paket ließ sich nicht installieren: {a}",
                "l'installation du paquet a échoué : {a}",
                "no se pudo instalar el paquete: {a}",
            ],
            E::UpdOr => [
                ", or ",
                " 또는 ",
                " または ",
                " 或 ",
                " 或 ",
                " oder ",
                " ou ",
                " o ",
            ],
            E::UpdNoSum => [
                "SHA256SUMS has no line for {a}",
                "SHA256SUMS 에 다음 파일의 줄이 없습니다: {a}",
                "SHA256SUMS に {a} の行がありません",
                "SHA256SUMS 中没有 {a} 的行",
                "SHA256SUMS 中沒有 {a} 的行",
                "SHA256SUMS hat keine Zeile für {a}",
                "SHA256SUMS n'a pas de ligne pour {a}",
                "SHA256SUMS no tiene línea para {a}",
            ],
            E::UpdSumDiffers => [
                "{a}: SHA-256 {b}, the release says {c}",
                "{a}: SHA-256 값이 다릅니다(받은 파일 {b}, 릴리스 {c})",
                "{a}: SHA-256 が {b} ですが、リリースでは {c} です",
                "{a}：SHA-256 为 {b}，而版本中写的是 {c}",
                "{a}：SHA-256 為 {b}，而版本中寫的是 {c}",
                "{a}: SHA-256 {b}, das Release nennt {c}",
                "{a} : SHA-256 {b}, la version indique {c}",
                "{a}: SHA-256 {b}, la versión indica {c}",
            ],
            E::UpdChanged => [
                "{a} changed after it was checked, so it was not installed: another program may have replaced it. Update again, or download it from {b}",
                "{a} 파일이 확인한 뒤에 바뀌어 설치하지 않았습니다. 다른 프로그램이 바꿔 놓았을 수 있습니다. 다시 업데이트하거나 {b} 에서 내려받으세요",
                "{a} は確認した後に変わったため、インストールしませんでした。ほかのプログラムが置き換えた可能性があります。もう一度アップデートするか、{b} からダウンロードしてください",
                "{a} 在检查之后被改动，因此没有安装；可能是其他程序替换了它。请重新更新，或从 {b} 下载",
                "{a} 在檢查之後被更動，因此沒有安裝；可能是其他程式替換了它。請重新更新，或從 {b} 下載",
                "{a} hat sich nach der Prüfung geändert und wurde deshalb nicht installiert: Ein anderes Programm hat die Datei vielleicht ersetzt. Noch einmal aktualisieren oder von {b} herunterladen",
                "{a} a changé après sa vérification et n'a donc pas été installé : un autre programme l'a peut-être remplacé. Relancez la mise à jour ou téléchargez-le depuis {b}",
                "{a} cambió después de comprobarlo, así que no se instaló: puede que otro programa lo haya sustituido. Actualice otra vez o descárguelo desde {b}",
            ],
            E::UpdReplace => [
                "replacing {a}: {b}",
                "바꿔 넣지 못함({a}): {b}",
                "{a} を置き換えられません: {b}",
                "无法替换 {a}：{b}",
                "無法取代 {a}：{b}",
                "{a} lässt sich nicht ersetzen: {b}",
                "impossible de remplacer {a} : {b}",
                "no se puede reemplazar {a}: {b}",
            ],
            E::UpdNotRelease => [
                "this program is not the release's {a} ({b})",
                "이 프로그램은 릴리스의 {a} 파일과 다릅니다({b})",
                "このプログラムはリリースの {a} ではありません({b})",
                "本程序不是该版本的 {a}({b})",
                "本程式不是該版本的 {a}({b})",
                "dieses Programm ist nicht das {a} des Releases ({b})",
                "ce programme n'est pas le {a} de la version ({b})",
                "este programa no es el {a} de la versión ({b})",
            ],
            E::SumsNotUtf8 => [
                "SHA256SUMS is not UTF-8",
                "SHA256SUMS 가 UTF-8 이 아닙니다",
                "SHA256SUMS が UTF-8 ではありません",
                "SHA256SUMS 不是 UTF-8 编码",
                "SHA256SUMS 不是 UTF-8 編碼",
                "SHA256SUMS ist kein UTF-8",
                "SHA256SUMS n'est pas en UTF-8",
                "SHA256SUMS no está en UTF-8",
            ],
            E::SumsNoLine => [
                "SHA256SUMS has no first line \"# floe {a}\" naming the version",
                "SHA256SUMS 첫 줄에 버전을 밝히는 \"# floe {a}\" 가 없습니다",
                "SHA256SUMS の先頭に、バージョンを示す行 \"# floe {a}\" がありません",
                "SHA256SUMS 的第一行没有标明版本的 \"# floe {a}\"",
                "SHA256SUMS 的第一行沒有標明版本的 \"# floe {a}\"",
                "SHA256SUMS hat keine erste Zeile \"# floe {a}\", die die Version nennt",
                "SHA256SUMS n'a pas de première ligne \"# floe {a}\" indiquant la version",
                "SHA256SUMS no tiene una primera línea \"# floe {a}\" que indique la versión",
            ],
            E::SumsLines => [
                "SHA256SUMS names a version on {a} lines, and a release has one",
                "SHA256SUMS 에 버전을 밝힌 줄이 {a}개 있습니다. 릴리스에는 하나만 있어야 합니다",
                "SHA256SUMS にバージョンを示す行が {a} 行あります。リリースでは 1 行です",
                "SHA256SUMS 有 {a} 行标明版本，而一个版本只应有一行",
                "SHA256SUMS 有 {a} 行標明版本，而一個版本只應有一行",
                "SHA256SUMS nennt eine Version in {a} Zeilen, ein Release hat eine",
                "SHA256SUMS indique une version sur {a} lignes, et une version n'en a qu'une",
                "SHA256SUMS indica una versión en {a} líneas, y una versión tiene una",
            ],
            E::SumsNotFirst => [
                "the version line of SHA256SUMS is line {a}, and a release has it first",
                "SHA256SUMS 의 버전 줄이 {a}번째 줄에 있습니다. 릴리스에서는 첫 줄이어야 합니다",
                "SHA256SUMS のバージョン行が {a} 行目にあります。リリースでは先頭です",
                "SHA256SUMS 的版本行在第 {a} 行，而应在第一行",
                "SHA256SUMS 的版本行在第 {a} 行，而應在第一行",
                "die Versionszeile von SHA256SUMS ist Zeile {a}, ein Release hat sie zuerst",
                "la ligne de version de SHA256SUMS est la ligne {a}, alors qu'elle vient en premier",
                "la línea de versión de SHA256SUMS es la línea {a}, y debe ir primero",
            ],
            E::SumsBadLine => [
                "the version line of SHA256SUMS, {a}, is not \"# floe \" and a version",
                "SHA256SUMS 의 버전 줄이 \"# floe \" 와 버전으로 되어 있지 않습니다: {a}",
                "SHA256SUMS のバージョン行が \"# floe \" とバージョンの形ではありません: {a}",
                "SHA256SUMS 的版本行 {a} 不是 \"# floe \" 加版本号",
                "SHA256SUMS 的版本行 {a} 不是 \"# floe \" 加版本號",
                "die Versionszeile von SHA256SUMS, {a}, ist nicht \"# floe \" und eine Version",
                "la ligne de version de SHA256SUMS, {a}, n'est pas \"# floe \" suivi d'une version",
                "la línea de versión de SHA256SUMS, {a}, no es \"# floe \" y una versión",
            ],
            E::SumsNotVersion => [
                "the version line of SHA256SUMS names {a}, which is not a version",
                "SHA256SUMS 의 버전 줄에 적힌 값이 버전이 아닙니다: {a}",
                "SHA256SUMS のバージョン行の {a} はバージョンではありません",
                "SHA256SUMS 的版本行写的 {a} 不是版本号",
                "SHA256SUMS 的版本行寫的 {a} 不是版本號",
                "die Versionszeile von SHA256SUMS nennt {a}, das keine Version ist",
                "la ligne de version de SHA256SUMS indique {a}, qui n'est pas une version",
                "la línea de versión de SHA256SUMS indica {a}, que no es una versión",
            ],
            E::SumsTagNotVersion => [
                "the tag {a} is not a version",
                "태그가 버전이 아닙니다: {a}",
                "タグ {a} はバージョンではありません",
                "标签 {a} 不是版本号",
                "標籤 {a} 不是版本號",
                "das Tag {a} ist keine Version",
                "l'étiquette {a} n'est pas une version",
                "la etiqueta {a} no es una versión",
            ],
            E::SumsDiffers => [
                "SHA256SUMS is signed as {a} and the release is tagged {b}",
                "SHA256SUMS 에 서명된 버전은 {a}, 릴리스 태그는 {b} 입니다",
                "SHA256SUMS は {a} として署名されていますが、リリースのタグは {b} です",
                "SHA256SUMS 签名的版本是 {a}，而版本标签是 {b}",
                "SHA256SUMS 簽署的版本是 {a}，而版本標籤是 {b}",
                "SHA256SUMS ist als {a} signiert, das Release trägt das Tag {b}",
                "SHA256SUMS est signé comme {a} et la version porte l'étiquette {b}",
                "SHA256SUMS está firmado como {a} y la versión tiene la etiqueta {b}",
            ],
            E::ReasonCopiesAtOnce => [
                "{a} copies are coming in already.",
                "이미 {a}개의 복사를 받고 있습니다.",
                "すでに {a} 件のコピーを受信中です。",
                "已有 {a} 个复制正在接收。",
                "已有 {a} 個複製正在接收。",
                "Es kommen schon {a} Kopien herein.",
                "{a} copies arrivent déjà.",
                "Ya están llegando {a} copias.",
            ],
            E::ReasonEntriesAtOnce => [
                "The copies coming in would hold more than {a} files and folders.",
                "받고 있는 복사들을 합치면 파일과 폴더가 {a}개를 넘습니다.",
                "受信中のコピーを合わせるとファイルとフォルダーが {a} 個を超えます。",
                "正在接收的复制合计将超过 {a} 个文件和文件夹。",
                "正在接收的複製合計將超過 {a} 個檔案和資料夾。",
                "Die hereinkommenden Kopien hätten mehr als {a} Dateien und Ordner.",
                "Les copies qui arrivent dépasseraient {a} fichiers et dossiers.",
                "Las copias que llegan superarían {a} archivos y carpetas.",
            ],
            E::ReasonAdminInFront => [
                "A window run as administrator is in front. Files dragged from another computer cannot be dropped then.",
                "관리자 권한으로 실행한 창이 앞에 있습니다. 그동안에는 다른 컴퓨터에서 끌어온 파일을 놓을 수 없습니다.",
                "管理者として実行したウィンドウが前面にあります。その間は、ほかのコンピューターからドラッグしたファイルをドロップできません。",
                "以管理员身份运行的窗口在前台。此时无法放下从其他电脑拖来的文件。",
                "以系統管理員身分執行的視窗在最前面。此時無法放下從其他電腦拖來的檔案。",
                "Ein als Administrator ausgeführtes Fenster ist im Vordergrund. Dateien, die von einem anderen Computer gezogen werden, lassen sich dann nicht ablegen.",
                "Une fenêtre exécutée en tant qu'administrateur est au premier plan. Les fichiers glissés depuis un autre ordinateur ne peuvent alors pas être déposés.",
                "Hay en primer plano una ventana ejecutada como administrador. Mientras tanto no se pueden soltar archivos arrastrados desde otro equipo.",
            ],
            E::ReasonNamesAtOnce => [
                "The names of the copies coming in would take more than {a}.",
                "받고 있는 복사들의 이름이 합쳐서 {a}를 넘습니다.",
                "受信中のコピーの名前が合わせて {a} を超えます。",
                "正在接收的复制的名称合计将超过 {a}。",
                "正在接收的複製的名稱合計將超過 {a}。",
                "Die Namen der hereinkommenden Kopien wären größer als {a}.",
                "Les noms des copies qui arrivent dépasseraient {a}.",
                "Los nombres de las copias que llegan superarían {a}.",
            ],
            E::ReasonNothingToSend => [
                "There was nothing to send in the copied files.",
                "복사한 파일에 보낼 것이 없습니다.",
                "コピーしたファイルに送るものがありません。",
                "复制的文件中没有可发送的内容。",
                "複製的檔案中沒有可傳送的內容。",
                "In den kopierten Dateien war nichts zu senden.",
                "Il n'y avait rien à envoyer dans les fichiers copiés.",
                "No había nada que enviar en los archivos copiados.",
            ],
            E::NameEmpty => [
                "A name in the copy is empty.",
                "복사에 빈 이름이 있습니다.",
                "コピーに空の名前があります。",
                "复制中有空名称。",
                "複製中有空名稱。",
                "Ein Name in der Kopie ist leer.",
                "Un nom de la copie est vide.",
                "Un nombre de la copia está vacío.",
            ],
            E::NameTooLong => [
                "A name in the copy is longer than {a} bytes.",
                "복사에 {a}바이트보다 긴 이름이 있습니다.",
                "コピーに {a} バイトを超える名前があります。",
                "复制中有超过 {a} 字节的名称。",
                "複製中有超過 {a} 位元組的名稱。",
                "Ein Name in der Kopie ist länger als {a} Bytes.",
                "Un nom de la copie dépasse {a} octets.",
                "Un nombre de la copia supera los {a} bytes.",
            ],
            E::NameChar => [
                "{a}: the character {b} is not allowed.",
                "{a}: {b} 문자는 쓸 수 없습니다.",
                "{a}: 文字 {b} は使えません。",
                "{a}：不允许使用字符 {b}。",
                "{a}：不允許使用字元 {b}。",
                "{a}: Das Zeichen {b} ist nicht erlaubt.",
                "{a} : le caractère {b} n'est pas autorisé.",
                "{a}: no se permite el carácter {b}.",
            ],
            E::NameAbsolute => [
                "{a} is an absolute path.",
                "{a}: 절대 경로입니다.",
                "{a}: 絶対パスです。",
                "{a}：是绝对路径。",
                "{a}：是絕對路徑。",
                "{a} ist ein absoluter Pfad.",
                "{a} est un chemin absolu.",
                "{a} es una ruta absoluta.",
            ],
            E::NameEmptyPart => [
                "{a} has an empty part.",
                "{a}: 비어 있는 경로 부분이 있습니다.",
                "{a}: 空のパス要素があります。",
                "{a}：有空的路径部分。",
                "{a}：有空的路徑部分。",
                "{a} hat einen leeren Teil.",
                "{a} a une partie vide.",
                "{a} tiene una parte vacía.",
            ],
            E::NamePartTooLong => [
                "{a} has a part longer than {b} UTF-16 units.",
                "{a}: UTF-16 기준 {b}자보다 긴 부분이 있습니다.",
                "{a}: UTF-16 で {b} 単位を超える部分があります。",
                "{a}：有超过 {b} 个 UTF-16 单位的部分。",
                "{a}：有超過 {b} 個 UTF-16 單位的部分。",
                "{a} hat einen Teil mit mehr als {b} UTF-16-Einheiten.",
                "{a} a une partie de plus de {b} unités UTF-16.",
                "{a} tiene una parte de más de {b} unidades UTF-16.",
            ],
            E::NamePartNotAllowed => [
                "{a}: the part {b} is not allowed.",
                "{a}: {b} 부분은 쓸 수 없습니다.",
                "{a}: {b} という要素は使えません。",
                "{a}：不允许 {b} 这一部分。",
                "{a}：不允許 {b} 這一部分。",
                "{a}: Der Teil {b} ist nicht erlaubt.",
                "{a} : la partie {b} n'est pas autorisée.",
                "{a}: no se permite la parte {b}.",
            ],
            E::NameDevice => [
                "{a}: {b} is a device name on Windows.",
                "{a}: Windows 의 장치 이름이라 쓸 수 없습니다({b}).",
                "{a}: {b} は Windows のデバイス名です。",
                "{a}：{b} 是 Windows 的设备名。",
                "{a}：{b} 是 Windows 的裝置名稱。",
                "{a}: {b} ist unter Windows ein Gerätename.",
                "{a} : {b} est un nom de périphérique sous Windows.",
                "{a}: {b} es un nombre de dispositivo en Windows.",
            ],
            E::FaultTooManyEntries => [
                "The offer lists {a} files and folders, more than {b}.",
                "보내온 목록에 파일과 폴더가 {a}개로 {b}개를 넘습니다.",
                "届いた一覧のファイルとフォルダーが {a} 個で、{b} 個を超えています。",
                "收到的列表有 {a} 个文件和文件夹，超过了 {b} 个。",
                "收到的清單有 {a} 個檔案和資料夾，超過了 {b} 個。",
                "Das Angebot nennt {a} Dateien und Ordner, mehr als {b}.",
                "L'offre liste {a} fichiers et dossiers, plus de {b}.",
                "La oferta lista {a} archivos y carpetas, más de {b}.",
            ],
            E::FaultFolderWithSize => [
                "The folder {a} came with a size ({b}).",
                "폴더 {a}에 크기가 붙어 왔습니다({b}).",
                "フォルダー {a} にサイズ ({b}) が付いています。",
                "文件夹 {a} 带有大小({b})。",
                "資料夾 {a} 帶有大小({b})。",
                "Der Ordner {a} kam mit einer Größe ({b}).",
                "Le dossier {a} est venu avec une taille ({b}).",
                "La carpeta {a} llegó con un tamaño ({b}).",
            ],
            E::FaultTwice => [
                "{a} is listed twice.",
                "{a}: 목록에 두 번 있습니다.",
                "{a} が一覧に二回あります。",
                "{a} 在列表中出现了两次。",
                "{a} 在清單中出現了兩次。",
                "{a} ist doppelt aufgeführt.",
                "{a} est listé deux fois.",
                "{a} aparece dos veces.",
            ],
            E::FaultBeforeFolder => [
                "{a} comes before its folder.",
                "{a}: 자기 폴더보다 앞에 있습니다.",
                "{a} がそのフォルダーより前にあります。",
                "{a} 出现在它的文件夹之前。",
                "{a} 出現在它的資料夾之前。",
                "{a} kommt vor seinem Ordner.",
                "{a} vient avant son dossier.",
                "{a} viene antes de su carpeta.",
            ],
            E::FaultSizeOverflow => [
                "The sizes add up past 2^64 bytes.",
                "크기를 합치면 2^64 바이트를 넘습니다.",
                "サイズの合計が 2^64 バイトを超えます。",
                "大小合计超过 2^64 字节。",
                "大小合計超過 2^64 位元組。",
                "Die Größen ergeben zusammen mehr als 2^64 Bytes.",
                "Les tailles additionnées dépassent 2^64 octets.",
                "Los tamaños suman más de 2^64 bytes.",
            ],
            E::FaultTooDeep => [
                "{a} is more than {b} folders deep.",
                "{a}: 폴더가 {b}단계보다 깊습니다.",
                "{a} はフォルダーの階層が {b} を超えています。",
                "{a} 的文件夹层级超过 {b} 层。",
                "{a} 的資料夾層級超過 {b} 層。",
                "{a} liegt mehr als {b} Ordner tief.",
                "{a} est à plus de {b} dossiers de profondeur.",
                "{a} está a más de {b} carpetas de profundidad.",
            ],
            E::FaultListing => [
                "The copied files could not be read: {a}.",
                "복사한 파일을 읽지 못했습니다: {a}.",
                "コピーしたファイルを読み込めませんでした: {a}。",
                "无法读取复制的文件：{a}。",
                "無法讀取複製的檔案：{a}。",
                "Die kopierten Dateien ließen sich nicht lesen: {a}.",
                "Les fichiers copiés n'ont pas pu être lus : {a}.",
                "No se pudieron leer los archivos copiados: {a}.",
            ],
            E::FaultMaking => [
                "Could not make the folder {a}: {b}.",
                "폴더를 만들지 못했습니다({a}): {b}.",
                "フォルダーを作成できませんでした({a}): {b}。",
                "无法创建文件夹 {a}：{b}。",
                "無法建立資料夾 {a}：{b}。",
                "Der Ordner {a} ließ sich nicht anlegen: {b}.",
                "Impossible de créer le dossier {a} : {b}.",
                "No se pudo crear la carpeta {a}: {b}.",
            ],
            E::FaultFreeSpace => [
                "Could not read the free space of {a}: {b}.",
                "남은 공간을 알 수 없습니다({a}): {b}.",
                "{a} の空き容量を読み取れませんでした: {b}。",
                "无法读取 {a} 的可用空间：{b}。",
                "無法讀取 {a} 的可用空間：{b}。",
                "Der freie Platz von {a} ließ sich nicht lesen: {b}.",
                "Impossible de lire l'espace libre de {a} : {b}.",
                "No se pudo leer el espacio libre de {a}: {b}.",
            ],
            E::FaultCreating => [
                "Could not create {a}: {b}.",
                "파일을 만들지 못했습니다({a}): {b}.",
                "{a} を作成できませんでした: {b}。",
                "无法创建 {a}：{b}。",
                "無法建立 {a}：{b}。",
                "{a} ließ sich nicht anlegen: {b}.",
                "Impossible de créer {a} : {b}.",
                "No se pudo crear {a}: {b}.",
            ],
            E::FaultWriting => [
                "Could not write {a}: {b}.",
                "파일에 쓰지 못했습니다({a}): {b}.",
                "{a} に書き込めませんでした: {b}。",
                "无法写入 {a}：{b}。",
                "無法寫入 {a}：{b}。",
                "{a} ließ sich nicht schreiben: {b}.",
                "Impossible d'écrire {a} : {b}.",
                "No se pudo escribir {a}: {b}.",
            ],
            E::FaultNoSource => [
                "{a} has no file to send it from.",
                "{a}: 보낼 원본 파일이 없습니다.",
                "{a} の送信元ファイルがありません。",
                "{a} 没有可发送的源文件。",
                "{a} 沒有可傳送的來源檔案。",
                "{a} hat keine Datei, aus der es gesendet wird.",
                "{a} n'a pas de fichier d'où l'envoyer.",
                "{a} no tiene un archivo desde el que enviarlo.",
            ],
            E::FaultOpen => [
                "Could not open {a}: {b}.",
                "열지 못했습니다({a}): {b}.",
                "{a} を開けませんでした: {b}。",
                "无法打开 {a}：{b}。",
                "無法開啟 {a}：{b}。",
                "{a} ließ sich nicht öffnen: {b}.",
                "Impossible d'ouvrir {a} : {b}.",
                "No se pudo abrir {a}: {b}.",
            ],
            E::FaultRead => [
                "Could not read {a}: {b}.",
                "읽지 못했습니다({a}): {b}.",
                "{a} を読み込めませんでした: {b}。",
                "无法读取 {a}：{b}。",
                "無法讀取 {a}：{b}。",
                "{a} ließ sich nicht lesen: {b}.",
                "Impossible de lire {a} : {b}.",
                "No se pudo leer {a}: {b}.",
            ],
            E::FaultShorter => [
                "{a} ended at {b} of {c} bytes.",
                "{a}: {c}바이트 중 {b}바이트에서 끝났습니다.",
                "{a} は {c} バイト中 {b} バイトで終わりました。",
                "{a} 在 {c} 字节中的第 {b} 字节处结束。",
                "{a} 在 {c} 位元組中的第 {b} 位元組處結束。",
                "{a} endete bei {b} von {c} Bytes.",
                "{a} s'est arrêté à {b} octets sur {c}.",
                "{a} terminó en {b} de {c} bytes.",
            ],
            E::FaultAfterLast => [
                "A piece ({a}) came after the last of the {b} files and folders offered.",
                "보내온 조각({a})이 목록의 파일과 폴더 {b}개를 넘어 왔습니다.",
                "断片 ({a}) が、届いた一覧の {b} 個のファイルとフォルダーの後に来ました。",
                "数据块({a})出现在所列 {b} 个文件和文件夹之后。",
                "資料區塊({a})出現在所列 {b} 個檔案和資料夾之後。",
                "Ein Stück ({a}) kam nach dem letzten der {b} angebotenen Dateien und Ordner.",
                "Un morceau ({a}) est arrivé après le dernier des {b} fichiers et dossiers offerts.",
                "Un fragmento ({a}) llegó después del último de los {b} archivos y carpetas ofrecidos.",
            ],
            E::FaultOutOfOrder => [
                "A piece ({a}) came out of order; {b} was next.",
                "조각({a})이 순서에 맞지 않게 왔습니다. 다음은 {b} 여야 합니다.",
                "断片 ({a}) が順番どおりに来ませんでした。次は {b} です。",
                "数据块({a})顺序不对；下一个应是 {b}。",
                "資料區塊({a})順序不對；下一個應是 {b}。",
                "Ein Stück ({a}) kam außer der Reihe; {b} war an der Reihe.",
                "Un morceau ({a}) est arrivé dans le désordre ; {b} était attendu.",
                "Un fragmento ({a}) llegó fuera de orden; tocaba {b}.",
            ],
            E::FaultPastFile => [
                "A piece ({a}) runs past the size of its file.",
                "조각({a})이 파일 크기를 넘습니다.",
                "断片 ({a}) がファイルのサイズを超えています。",
                "数据块({a})超出了文件大小。",
                "資料區塊({a})超出了檔案大小。",
                "Ein Stück ({a}) reicht über die Größe seiner Datei hinaus.",
                "Un morceau ({a}) dépasse la taille de son fichier.",
                "Un fragmento ({a}) supera el tamaño de su archivo.",
            ],
            E::FaultPastTotal => [
                "A piece ({a}) runs past the {b} bytes offered.",
                "조각({a})이 알려 온 {b}바이트를 넘습니다.",
                "断片 ({a}) が届いた一覧の {b} バイトを超えています。",
                "数据块({a})超出了所列的 {b} 字节。",
                "資料區塊({a})超出了所列的 {b} 位元組。",
                "Ein Stück ({a}) reicht über die angebotenen {b} Bytes hinaus.",
                "Un morceau ({a}) dépasse les {b} octets offerts.",
                "Un fragmento ({a}) supera los {b} bytes ofrecidos.",
            ],
            E::FaultNoFile => [
                "No file was open to write a piece to.",
                "조각을 쓸 파일이 열려 있지 않았습니다.",
                "断片を書き込むファイルが開いていませんでした。",
                "没有打开可写入数据块的文件。",
                "沒有開啟可寫入資料區塊的檔案。",
                "Keine Datei war offen, um ein Stück zu schreiben.",
                "Aucun fichier n'était ouvert pour y écrire un morceau.",
                "No había ningún archivo abierto para escribir un fragmento.",
            ],
            E::FaultEndedShort => [
                "The copy ended with {a} of {b} bytes.",
                "{b}바이트 중 {a}바이트만 받고 끝났습니다.",
                "{b} バイト中 {a} バイトで終わりました。",
                "复制在 {b} 字节中的 {a} 字节处结束。",
                "複製在 {b} 位元組中的 {a} 位元組處結束。",
                "Die Kopie endete mit {a} von {b} Bytes.",
                "La copie s'est terminée avec {a} octets sur {b}.",
                "La copia terminó con {a} de {b} bytes.",
            ],
            E::FaultSaid => [
                "The copy it came from was not received: {a}.",
                "전달하던 복사를 받지 못했습니다: {a}.",
                "元のコピーを受信できませんでした: {a}。",
                "所转发的复制未能接收：{a}。",
                "所轉送的複製未能接收：{a}。",
                "Die Kopie, aus der sie kam, wurde nicht empfangen: {a}.",
                "La copie d'où elle venait n'a pas été reçue : {a}.",
                "La copia de la que venía no se recibió: {a}.",
            ],
            E::NeedsAccess => [
                "Waiting for Accessibility: allow Floe (or the terminal it runs in) under System Settings > Privacy & Security > Accessibility; it goes on by itself",
                "손쉬운 사용 권한을 기다리는 중: 시스템 설정 > 개인정보 보호 및 보안 > 손쉬운 사용에서 Floe(또는 Floe 를 실행한 터미널)를 허용하세요. 허용하면 저절로 이어집니다",
                "アクセシビリティの許可を待っています: システム設定 > プライバシーとセキュリティ > アクセシビリティで Floe (または実行しているターミナル) を許可してください。許可すると自動で続きます",
                "正在等待辅助功能权限：请在“系统设置 > 隐私与安全性 > 辅助功能”中允许 Floe(或运行它的终端)；允许后会自动继续",
                "正在等待輔助使用權限：請在「系統設定 > 隱私權與安全性 > 輔助使用」中允許 Floe(或執行它的終端機)；允許後會自動繼續",
                "Warte auf Bedienungshilfen: Floe (oder das Terminal, in dem es läuft) unter Systemeinstellungen > Datenschutz & Sicherheit > Bedienungshilfen erlauben; es geht von selbst weiter",
                "En attente d'Accessibilité : autorisez Floe (ou le terminal où il tourne) dans Réglages Système > Confidentialité et sécurité > Accessibilité ; il reprend tout seul",
                "Esperando Accesibilidad: permita Floe (o el terminal en que se ejecuta) en Ajustes del Sistema > Privacidad y seguridad > Accesibilidad; continúa solo",
            ],
            E::NeedsAccessInput => [
                "Waiting for Accessibility: allow Floe (or the terminal it runs in) under System Settings > Privacy & Security > Accessibility, and Input Monitoring too; it goes on by itself",
                "손쉬운 사용 권한을 기다리는 중: 시스템 설정 > 개인정보 보호 및 보안의 손쉬운 사용과 입력 모니터링에서 Floe(또는 Floe 를 실행한 터미널)를 허용하세요. 허용하면 저절로 이어집니다",
                "アクセシビリティの許可を待っています: システム設定 > プライバシーとセキュリティのアクセシビリティと入力監視で Floe (または実行しているターミナル) を許可してください。許可すると自動で続きます",
                "正在等待辅助功能权限：请在“系统设置 > 隐私与安全性”的“辅助功能”和“输入监控”中允许 Floe(或运行它的终端)；允许后会自动继续",
                "正在等待輔助使用權限：請在「系統設定 > 隱私權與安全性」的「輔助使用」和「輸入監控」中允許 Floe(或執行它的終端機)；允許後會自動繼續",
                "Warte auf Bedienungshilfen: Floe (oder das Terminal, in dem es läuft) unter Systemeinstellungen > Datenschutz & Sicherheit > Bedienungshilfen und auch unter Eingabeüberwachung erlauben; es geht von selbst weiter",
                "En attente d'Accessibilité : autorisez Floe (ou le terminal où il tourne) dans Réglages Système > Confidentialité et sécurité > Accessibilité, ainsi que dans Surveillance de l'entrée ; il reprend tout seul",
                "Esperando Accesibilidad: permita Floe (o el terminal en que se ejecuta) en Ajustes del Sistema > Privacidad y seguridad > Accesibilidad, y también en Monitorización de entrada; continúa solo",
            ],
            E::NoSettingsWindow => [
                "The settings window cannot open.",
                "설정 창을 열 수 없습니다.",
                "設定ウィンドウを開けません。",
                "无法打开设置窗口。",
                "無法開啟設定視窗。",
                "Das Einstellungsfenster lässt sich nicht öffnen.",
                "Impossible d'ouvrir la fenêtre des réglages.",
                "No se puede abrir la ventana de ajustes.",
            ],
            E::NoInfoWindow => [
                "The About Floe window cannot open.",
                "Floe 정보 창을 열 수 없습니다.",
                "「Floe について」ウィンドウを開けません。",
                "无法打开“关于 Floe”窗口。",
                "無法開啟「關於 Floe」視窗。",
                "Das Fenster „Über Floe“ lässt sich nicht öffnen.",
                "Impossible d'ouvrir la fenêtre « À propos de Floe ».",
                "No se puede abrir la ventana «Acerca de Floe».",
            ],
            E::NoOpenGl => [
                "This computer's graphics driver does not support OpenGL 2.0, and drawing the \
                 window another way did not work either. This can happen over Remote Desktop \
                 and in virtual machines.",
                "이 컴퓨터의 그래픽 드라이버가 OpenGL 2.0 을 지원하지 않고, 다른 방식으로 창을 \
                 그리는 것도 되지 않았습니다. 원격 데스크톱이나 가상 머신에서 이런 일이 있습니다.",
                "このコンピューターのグラフィックドライバーは OpenGL 2.0 に対応しておらず、ほかの\
                 方法でもウィンドウを描画できませんでした。リモートデスクトップや仮想マシンで起こる\
                 ことがあります。",
                "这台电脑的显卡驱动不支持 OpenGL 2.0，换用其他方式绘制窗口也没有成功。远程桌面和\
                 虚拟机中可能出现这种情况。",
                "這台電腦的顯示卡驅動程式不支援 OpenGL 2.0，改用其他方式繪製視窗也沒有成功。遠端\
                 桌面和虛擬機器中可能出現這種情況。",
                "Der Grafiktreiber dieses Computers unterstützt OpenGL 2.0 nicht, und auch auf \
                 anderem Weg ließ sich das Fenster nicht zeichnen. Das kommt über Remotedesktop \
                 und in virtuellen Maschinen vor.",
                "Le pilote graphique de cet ordinateur ne prend pas en charge OpenGL 2.0, et \
                 l'affichage de la fenêtre par un autre moyen a échoué aussi. Cela arrive via le \
                 Bureau à distance et dans les machines virtuelles.",
                "El controlador gráfico de este equipo no admite OpenGL 2.0, y dibujar la ventana \
                 de otra forma tampoco funcionó. Puede ocurrir en Escritorio remoto y en máquinas \
                 virtuales.",
            ],
            E::PortForbidden => [
                "The system does not let Floe use its port: ask its administrator",
                "시스템이 Floe 의 포트 사용을 막고 있습니다: 관리자에게 문의하세요",
                "システムが Floe のポート使用を許可していません: 管理者にお問い合わせください",
                "系统不允许 Floe 使用它的端口：请联系管理员",
                "系統不允許 Floe 使用它的連接埠：請聯絡管理員",
                "Das System lässt Floe den Port nicht nutzen: Administrator fragen",
                "Le système refuse à Floe son port : voyez son administrateur",
                "El sistema no permite a Floe usar su puerto: consulte al administrador",
            ],
            E::NoCodeMade => [
                "The security policy of this system (on SELinux, deny_execmem) keeps programs from \
                 making code as they run, which drawing a window without a graphics card needs. \
                 The administrator of this computer can tell more.",
                "이 시스템의 보안 정책(SELinux 에서는 deny_execmem)이 프로그램이 실행 중에 코드를 \
                 만드는 것을 막고 있습니다. 그래픽 카드 없이 창을 그리려면 그것이 필요합니다. \
                 자세한 것은 이 컴퓨터의 관리자에게 문의하세요.",
                "このシステムのセキュリティポリシー (SELinux では deny_execmem) は、プログラムが実行中に\
                 コードを作ることを禁じています。グラフィックカードなしでウィンドウを描くにはそれが必要\
                 です。詳しくはこのコンピューターの管理者にお問い合わせください。",
                "此系统的安全策略(在 SELinux 中为 deny_execmem)禁止程序在运行时生成代码，而没有显卡时\
                 绘制窗口需要这样做。详情请咨询这台电脑的管理员。",
                "此系統的安全性原則(在 SELinux 中為 deny_execmem)禁止程式在執行時產生程式碼，而沒有\
                 顯示卡時繪製視窗需要這樣做。詳情請洽這台電腦的管理員。",
                "Die Sicherheitsrichtlinie dieses Systems (bei SELinux deny_execmem) verbietet \
                 Programmen, zur Laufzeit Code zu erzeugen; ohne Grafikkarte braucht das Zeichnen \
                 eines Fensters das. Näheres weiß der Administrator dieses Computers.",
                "La politique de sécurité de ce système (deny_execmem sous SELinux) empêche les \
                 programmes de créer du code pendant leur exécution, ce qu'il faut pour dessiner \
                 une fenêtre sans carte graphique. L'administrateur de cet ordinateur peut en dire \
                 plus.",
                "La política de seguridad de este sistema (deny_execmem en SELinux) impide que los \
                 programas creen código mientras se ejecutan, algo necesario para dibujar una \
                 ventana sin tarjeta gráfica. El administrador de este equipo puede decirle más.",
            ],
            E::SetUpInFile => [
                "Floe can be set up without the window, in the settings file {a}:\n\
                 - on the server, run `floe pair --save` and add the line `side = right` (the \
                 side the client's screen is on: left, right, top or bottom);\n\
                 - on a client, add `server = ` followed by the server's address, and \
                 `secret = ` followed by the pairing string `floe pair --save` printed on the \
                 server.\n\
                 Then run `floe install server` or `floe install client`.",
                "창 없이도 설정 파일 {a} 에서 설정할 수 있습니다.\n\
                 - 서버: `floe pair --save` 를 실행하고 `side = right` 줄을 넣습니다(클라이언트 \
                 화면이 있는 쪽: left, right, top, bottom).\n\
                 - 클라이언트: `server = ` 뒤에 서버 주소를, `secret = ` 뒤에 서버에서 \
                 `floe pair --save` 가 출력한 페어링 문자열을 적습니다.\n\
                 그다음 `floe install server` 나 `floe install client` 를 실행합니다.",
                "ウィンドウがなくても、設定ファイル {a} で設定できます。\n\
                 - サーバー: `floe pair --save` を実行し、`side = right` の行を加えます(クライアント\
                 の画面がある側: left、right、top、bottom)。\n\
                 - クライアント: `server = ` の後にサーバーのアドレスを、`secret = ` の後にサーバー\
                 で `floe pair --save` が表示したペアリング文字列を書きます。\n\
                 そのあと `floe install server` または `floe install client` を実行します。",
                "没有窗口也可以在设置文件 {a} 中设置：\n\
                 - 服务器：运行 `floe pair --save`，并加入一行 `side = right`(客户端屏幕所在的\
                 一侧：left、right、top 或 bottom)。\n\
                 - 客户端：在 `server = ` 后写服务器地址，在 `secret = ` 后写服务器上 \
                 `floe pair --save` 输出的配对字符串。\n\
                 然后运行 `floe install server` 或 `floe install client`。",
                "沒有視窗也可以在設定檔 {a} 中設定：\n\
                 - 伺服器：執行 `floe pair --save`，並加入一行 `side = right`(用戶端螢幕所在的\
                 一側：left、right、top 或 bottom)。\n\
                 - 用戶端：在 `server = ` 後寫伺服器位址，在 `secret = ` 後寫伺服器上 \
                 `floe pair --save` 輸出的配對字串。\n\
                 然後執行 `floe install server` 或 `floe install client`。",
                "Floe lässt sich auch ohne das Fenster einrichten, in der Einstellungsdatei {a}:\n\
                 - auf dem Server `floe pair --save` ausführen und die Zeile `side = right` \
                 hinzufügen (die Seite, auf der der Bildschirm des Clients liegt: left, right, top \
                 oder bottom);\n\
                 - auf einem Client `server = ` mit der Adresse des Servers eintragen und \
                 `secret = ` mit der Kopplungszeichenfolge, die `floe pair --save` auf dem Server \
                 ausgegeben hat.\n\
                 Danach `floe install server` oder `floe install client` ausführen.",
                "Floe peut se configurer sans la fenêtre, dans le fichier de réglages {a} :\n\
                 - sur le serveur, lancez `floe pair --save` et ajoutez la ligne `side = right` \
                 (le côté où se trouve l'écran du client : left, right, top ou bottom) ;\n\
                 - sur un client, ajoutez `server = ` suivi de l'adresse du serveur, et \
                 `secret = ` suivi de la chaîne d'appairage affichée par `floe pair --save` sur \
                 le serveur.\n\
                 Lancez ensuite `floe install server` ou `floe install client`.",
                "Floe se puede configurar sin la ventana, en el archivo de ajustes {a}:\n\
                 - en el servidor, ejecute `floe pair --save` y añada la línea `side = right` (el \
                 lado en que está la pantalla del cliente: left, right, top o bottom);\n\
                 - en un cliente, añada `server = ` seguido de la dirección del servidor, y \
                 `secret = ` seguido de la cadena de emparejamiento que mostró `floe pair --save` \
                 en el servidor.\n\
                 Después ejecute `floe install server` o `floe install client`.",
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

    /// [`E::fill`] with `{c}` too.
    fn fill3(self, lang: Lang, a: &str, b: &str, c: &str) -> String {
        self.fill(lang, a, b).replace("{c}", c)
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
        Error::BadTheme(v) => one(E::BadTheme, &quoted(v)),
        Error::BadNotify(v) => one(E::BadNotify, &quoted(v)),
        Error::BadSecureDesktop(v) => one(E::BadSecureDesktop, &quoted(v)),
        Error::BadCross(v) => one(E::BadCross, &quoted(v)),
        Error::BadCrossKeys(v) => one(E::BadCrossKeys, &quoted(v)),
        Error::BadHotkey(v) => one(E::BadHotkey, &quoted(v)),
        Error::NotOnOff(v) => one(E::NotOnOff, &quoted(v)),
        Error::NotAnEvery(v) => one(E::NotAnEvery, &quoted(v)),
        Error::ClientMonitor => E::ClientMonitor.text(lang).to_string(),
        Error::UnknownKey(k) => one(E::UnknownKey, &quoted(k)),
        Error::BadName(n) => one(E::BadName, &quoted(n)),
        Error::ServerName => E::ServerName.text(lang).to_string(),
        Error::BadProfileName(n) => {
            E::BadProfileName.fill(lang, &quoted(n), &crate::config::NAME_MAX.to_string())
        }
        Error::NoEquals(Some(k)) => one(E::NoEquals, &quoted(k)),
        Error::NoEquals(None) => E::NotAPair.text(lang).to_string(),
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
        Error::BadSplit(v) => {
            E::BadSplit.fill(lang, &quoted(v), &crate::config::SPLIT_MAX.to_string())
        }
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
        PlanError::SplitOf(n) => client(n, E::PlanSplitOf),
        PlanError::NotPlaced { client, of } => {
            E::PlanNotPlaced.fill(lang, &name(client), &quoted(of))
        }
        PlanError::NoWayBack(n) => E::PlanNoWayBack.fill(lang, &name(n), ""),
    }
}

/// The name of `part` in `lang`.
fn part(p: Part, lang: Lang) -> &'static str {
    let k = match p {
        Part::CopyProgram => E::PartCopyProgram,
        Part::Program => E::PartProgram,
        Part::OldProgram => E::PartOldProgram,
        Part::Icon => E::PartIcon,
        Part::IconFolder => E::PartIconFolder,
        Part::MenuEntry => E::PartMenuEntry,
        Part::MenuEntryFolder => E::PartMenuEntryFolder,
        Part::AutostartEntry => E::PartAutostartEntry,
        Part::AutostartFolder => E::PartAutostartFolder,
        Part::Autostart => E::PartAutostart,
        Part::LaunchAgent => E::PartLaunchAgent,
        Part::LaunchAgentFolder => E::PartLaunchAgentFolder,
        Part::StartMenuEntry => E::PartStartMenuEntry,
        Part::CopyPlaceholders => E::PartCopyPlaceholders,
        Part::NotificationName => E::PartNotificationName,
        Part::NotificationIcon => E::PartNotificationIcon,
        Part::RunningFloe => E::PartRunningFloe,
        Part::Helper => E::PartHelper,
        Part::ReceivedFiles => E::PartReceivedFiles,
        Part::Settings => E::PartSettings,
        Part::Permissions => E::PartPermissions,
        Part::Log => E::PartLog,
        Part::Locks => E::PartLocks,
    };
    k.text(lang)
}

/// What an install, uninstall or start error says in `lang`.
pub fn install(e: &InstallError, lang: Lang) -> String {
    use InstallError as I;
    let path = |p: &Path| p.display().to_string();
    let one = |k: E, a: &str| k.fill(lang, a, "");
    let text = |k: E| k.text(lang).to_string();
    match e {
        I::Make(p, why) => E::InstMake.fill(lang, part(*p, lang), why),
        I::Remove(p, e) => E::InstRemove.fill(lang, part(*p, lang), &install(e, lang)),
        I::System(why) => why.clone(),
        I::NoProgram(why) => one(E::InstNoProgram, why),
        I::NoFolder => text(E::NoFolder),
        I::AskQuit(why) => one(E::InstAskQuit, why),
        I::DidNotQuit => text(E::InstDidNotQuit),
        I::Spawn(p, why) => E::InstSpawn.fill(lang, &path(p), why),
        I::EndedAtOnce(status, log) => E::InstEndedAtOnce.fill(lang, status, &path(log)),
        I::Elevated => text(E::InstElevated),
        I::Unsupported => text(E::InstUnsupported),
        I::RegFailed => text(E::InstRegFailed),
        I::Firewall(at) => one(E::InstFirewall, &path(at)),
        I::MacFirewall(at) => one(E::InstMacFirewall, &path(at)),
        I::Helper(p) => crate::settings_ui::helper_problem(p, lang),
        I::Tool(tool, why) => E::InstTool.fill(lang, tool, why),
        I::At(p, why) => E::InstAt.fill(lang, &path(p), why),
        I::NotZip => text(E::InstNotZip),
        I::Zip64 => text(E::InstZip64),
        I::ZipEmpty => text(E::InstZipEmpty),
        I::ZipBroken => text(E::InstZipBroken),
        I::ZipShort => text(E::InstZipShort),
        I::ZipOutside(name) => one(E::InstZipOutside, &quoted(name)),
        I::ZipLink(name) => one(E::InstZipLink, &quoted(name)),
        I::NoAppProgram => text(E::InstNoAppProgram),
        I::DownloadLink(p) => one(E::InstDownloadLink, &path(p)),
        I::NoRole => text(E::InstNoRole),
        I::NotSetUp(why) => one(E::InstNotSetUp, why),
    }
}

/// What an update error says in `lang`.
pub fn update(e: &UpdateError, lang: Lang) -> String {
    use UpdateError as U;
    let one = |k: E, a: &str| k.fill(lang, a, "");
    let text = |k: E| k.text(lang).to_string();
    match e {
        U::NoRelease => text(E::UpdNoRelease),
        U::NoAppRelease => text(E::UpdNoAppRelease),
        U::Get(url, why) => E::UpdGet.fill(lang, url, why),
        U::Read(url, why) => E::UpdRead.fill(lang, url, why),
        U::TooLarge(url, limit) => E::UpdTooLarge.fill(lang, url, &limit.to_string()),
        U::NoTag => text(E::UpdNoTag),
        U::NoAsset { tag, name } => E::UpdNoAsset.fill(lang, tag, name),
        U::NoSig(tag) => E::UpdNoSig.fill(lang, tag, crate::update::RELEASES_PAGE),
        U::BadSig(tag) => one(E::UpdBadSig, tag),
        U::Version(tag, e) => {
            E::UpdVersion.fill3(lang, tag, &sums(e, lang), crate::update::RELEASES_PAGE)
        }
        U::Managed { by, update } => {
            let by = match *by {
                crate::install::SYSTEM_PACKAGES => E::UpdSystemPackages.text(lang),
                crate::install::AUR_HELPER => E::UpdAurHelper.text(lang),
                by => by,
            };
            let update = update.replace(E::UpdOr.text(Lang::En), E::UpdOr.text(lang));
            E::UpdManaged.fill(lang, by, &update)
        }
        U::Package { why, command } => {
            let why = match why {
                PackageFailure::NoPkexec => text(E::UpdNoPkexec),
                PackageFailure::Cancelled => text(E::UpdCancelled),
                PackageFailure::NotAuthorized => text(E::UpdNotAuthorized),
                PackageFailure::Failed(said) => one(E::UpdPackageFailed, said),
            };
            E::UpdPackage.fill3(lang, &why, command, crate::update::RELEASES_PAGE)
        }
        U::Keep(p, why) => E::Write.fill(lang, &p.display().to_string(), why),
        U::NoSum(name) => one(E::UpdNoSum, name),
        U::SumDiffers { name, got, want } => E::UpdSumDiffers.fill3(lang, name, got, want),
        U::Changed(name) => E::UpdChanged.fill(lang, name, crate::update::RELEASES_PAGE),
        U::NoProgram(why) => one(E::InstNoProgram, why),
        U::Replace(p, why) => E::UpdReplace.fill(lang, &p.display().to_string(), why),
        U::ReplaceBundle(p, e) => {
            E::UpdReplace.fill(lang, &p.display().to_string(), &install(e, lang))
        }
        U::ReadSelf(p, why) => E::Read.fill(lang, &p.display().to_string(), why),
        U::NotRelease(alone, e) => E::UpdNotRelease.fill(lang, alone, &update(e, lang)),
    }
}

/// What a refused `SHA256SUMS` version line says in `lang`.
fn sums(e: &SumsError, lang: Lang) -> String {
    let one = |k: E, a: &str| k.fill(lang, a, "");
    match e {
        SumsError::NotUtf8 => E::SumsNotUtf8.text(lang).to_string(),
        SumsError::NoLine(tag) => one(E::SumsNoLine, tag),
        SumsError::Lines(n) => one(E::SumsLines, &n.to_string()),
        SumsError::NotFirst(n) => one(E::SumsNotFirst, &n.to_string()),
        SumsError::BadLine(line) => one(E::SumsBadLine, &quoted(line)),
        SumsError::NotVersion(v) => one(E::SumsNotVersion, &quoted(v)),
        SumsError::TagNotVersion(tag) => one(E::SumsTagNotVersion, &quoted(tag)),
        SumsError::Differs { version, tag } => E::SumsDiffers.fill(lang, version, tag),
    }
}

/// What a copy's reason, one the notifications have no words of their own
/// for, says in `lang`: those of copies coming in at once, nothing to send,
/// and what went wrong with the files.
pub fn copy_reason(why: &Reason, lang: Lang) -> String {
    use clip::files::{COMING_ENTRIES_MAX, COMING_MAX, COMING_NAMES_MAX};
    let n = |k: E, n: usize| k.fill(lang, &n.to_string(), "");
    match why {
        Reason::CopiesAtOnce => n(E::ReasonCopiesAtOnce, COMING_MAX),
        Reason::EntriesAtOnce => n(E::ReasonEntriesAtOnce, COMING_ENTRIES_MAX),
        Reason::NamesAtOnce => {
            let size = size_text(COMING_NAMES_MAX as u64);
            E::ReasonNamesAtOnce.fill(lang, &size, "")
        }
        Reason::NothingToSend => E::ReasonNothingToSend.text(lang).to_string(),
        Reason::AdminInFront => E::ReasonAdminInFront.text(lang).to_string(),
        Reason::Failed(f) => fault(f, lang),
        other => crate::notify::reason_text(other, lang),
    }
}

/// What went wrong with the files of a copy, in `lang`.
fn fault(f: &Fault, lang: Lang) -> String {
    let path = |p: &Path| p.display().to_string();
    let piece = |index: &u32, offset: &u64| format!("{index}@{offset}");
    match f {
        Fault::Name(n) => name_fault(n, lang),
        Fault::TooManyEntries(n) => {
            E::FaultTooManyEntries.fill(lang, &n.to_string(), &MAX_ENTRIES.to_string())
        }
        Fault::FolderWithSize { name, size } => {
            E::FaultFolderWithSize.fill(lang, &shown(name), &size_text(*size))
        }
        Fault::Twice(name) => E::FaultTwice.fill(lang, &shown(name), ""),
        Fault::BeforeFolder(name) => E::FaultBeforeFolder.fill(lang, &shown(name), ""),
        Fault::SizeOverflow => E::FaultSizeOverflow.text(lang).to_string(),
        Fault::TooDeep(p) => E::FaultTooDeep.fill(lang, &path(p), &DEPTH_MAX.to_string()),
        Fault::Listing(why) => E::FaultListing.fill(lang, why, ""),
        Fault::Making(p, why) => E::FaultMaking.fill(lang, &path(p), why),
        Fault::FreeSpace(p, why) => E::FaultFreeSpace.fill(lang, &path(p), why),
        Fault::Creating(name, why) => E::FaultCreating.fill(lang, &shown(name), why),
        Fault::Writing(name, why) => E::FaultWriting.fill(lang, &shown(name), why),
        Fault::NoSource(name) => E::FaultNoSource.fill(lang, &shown(name), ""),
        Fault::Open(src, why) => E::FaultOpen.fill(lang, src, why),
        Fault::Read(src, why) => E::FaultRead.fill(lang, src, why),
        Fault::Shorter { src, at, size } => {
            E::FaultShorter.fill3(lang, src, &at.to_string(), &size.to_string())
        }
        Fault::AfterLast {
            index,
            offset,
            count,
        } => E::FaultAfterLast.fill(lang, &piece(index, offset), &count.to_string()),
        Fault::OutOfOrder {
            index,
            offset,
            want_index,
            want_offset,
        } => E::FaultOutOfOrder.fill(
            lang,
            &piece(index, offset),
            &format!("{want_index}@{want_offset}"),
        ),
        Fault::PastFile { index, offset } => E::FaultPastFile.fill(lang, &piece(index, offset), ""),
        Fault::PastTotal {
            index,
            offset,
            total,
        } => E::FaultPastTotal.fill(lang, &piece(index, offset), &total.to_string()),
        Fault::NoFile => E::FaultNoFile.text(lang).to_string(),
        Fault::EndedShort { received, total } => {
            E::FaultEndedShort.fill(lang, &received.to_string(), &total.to_string())
        }
        Fault::Checksum => crate::notify::reason_text(&Reason::Checksum, lang),
        // A reason said as text: in words of the language when it is one
        // of the copy code's own.
        Fault::Said(why) => match Reason::of(why) {
            Reason::Failed(Fault::Said(_)) => E::FaultSaid.fill(lang, why, ""),
            known => crate::notify::reason_text(&known, lang),
        },
    }
}

/// What is wrong with a name of a copy, in `lang`.
fn name_fault(n: &NameFault, lang: Lang) -> String {
    match n {
        NameFault::Empty => E::NameEmpty.text(lang).to_string(),
        NameFault::TooLong => E::NameTooLong.fill(lang, &NAME_MAX.to_string(), ""),
        NameFault::Char { name, ch } => {
            E::NameChar.fill(lang, &shown(name), &ch.escape_unicode().to_string())
        }
        NameFault::Absolute(name) => E::NameAbsolute.fill(lang, &shown(name), ""),
        NameFault::EmptyPart(name) => E::NameEmptyPart.fill(lang, &shown(name), ""),
        NameFault::PartTooLong(name) => {
            E::NamePartTooLong.fill(lang, &shown(name), &PART_MAX.to_string())
        }
        NameFault::PartNotAllowed { name, part } => {
            E::NamePartNotAllowed.fill(lang, &shown(name), &shown(part))
        }
        NameFault::Device { name, part } => E::NameDevice.fill(lang, &shown(name), &shown(part)),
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
            Error::BadTheme("blue".into()),
            Error::BadNotify("maybe".into()),
            Error::BadSecureDesktop("yes".into()),
            Error::BadCross("yes".into()),
            Error::BadCrossKeys("yes".into()),
            Error::BadHotkey("yes".into()),
            Error::NotOnOff("yes".into()),
            Error::NotAnEvery("6".into()),
            Error::ClientMonitor,
            Error::UnknownKey("colour".into()),
            Error::BadName("a b".into()),
            Error::ServerName,
            Error::BadProfileName("a.b".into()),
            Error::NoEquals(Some("side".into())),
            Error::NoEquals(None),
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
            Error::BadSplit("0".into()),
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
                | Error::BadTheme(_)
                | Error::BadNotify(_)
                | Error::BadSecureDesktop(_)
                | Error::BadCross(_)
                | Error::BadCrossKeys(_)
                | Error::BadHotkey(_)
                | Error::NotOnOff(_)
                | Error::NotAnEvery(_)
                | Error::ClientMonitor
                | Error::UnknownKey(_)
                | Error::BadName(_)
                | Error::ServerName
                | Error::BadProfileName(_)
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
                | Error::BadSplit(_)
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
            PlanError::SplitOf(Some("desk".into())),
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
                | PlanError::SplitOf(_)
                | PlanError::NotPlaced { .. }
                | PlanError::NoWayBack(_) => {}
            }
        }
        all
    }

    /// One of each install error, as [`config_errors`]. Every part shows
    /// in one of them.
    fn install_errors() -> Vec<InstallError> {
        use InstallError as I;
        let why = || "Permission denied (os error 13)".to_string();
        let path = || PathBuf::from("/h/.local/bin/floe");
        let parts = [
            Part::CopyProgram,
            Part::Program,
            Part::OldProgram,
            Part::Icon,
            Part::IconFolder,
            Part::MenuEntry,
            Part::MenuEntryFolder,
            Part::AutostartEntry,
            Part::AutostartFolder,
            Part::Autostart,
            Part::LaunchAgent,
            Part::LaunchAgentFolder,
            Part::StartMenuEntry,
            Part::CopyPlaceholders,
            Part::NotificationName,
            Part::NotificationIcon,
            Part::RunningFloe,
            Part::Helper,
            Part::ReceivedFiles,
            Part::Settings,
            Part::Permissions,
            Part::Log,
            Part::Locks,
        ];
        for p in parts {
            match p {
                Part::CopyProgram
                | Part::Program
                | Part::OldProgram
                | Part::Icon
                | Part::IconFolder
                | Part::MenuEntry
                | Part::MenuEntryFolder
                | Part::AutostartEntry
                | Part::AutostartFolder
                | Part::Autostart
                | Part::LaunchAgent
                | Part::LaunchAgentFolder
                | Part::StartMenuEntry
                | Part::CopyPlaceholders
                | Part::NotificationName
                | Part::NotificationIcon
                | Part::RunningFloe
                | Part::Helper
                | Part::ReceivedFiles
                | Part::Settings
                | Part::Permissions
                | Part::Log
                | Part::Locks => {}
            }
        }
        let mut all: Vec<InstallError> = parts.iter().map(|&p| I::Make(p, why())).collect();
        all.extend([
            I::Remove(Part::Program, Box::new(I::System(why()))),
            I::Remove(Part::RunningFloe, Box::new(I::DidNotQuit)),
            I::NoProgram(why()),
            I::NoFolder,
            I::AskQuit(why()),
            I::DidNotQuit,
            I::Spawn(path(), why()),
            I::EndedAtOnce("exit status: 1".into(), PathBuf::from("/h/floe.log")),
            I::Elevated,
            I::Unsupported,
            I::RegFailed,
            I::Firewall(path()),
            I::MacFirewall(PathBuf::from("/Users/u/Applications/Floe.app")),
            I::Remove(
                Part::Helper,
                Box::new(I::Helper(crate::service::Problem::Declined)),
            ),
            I::Tool("launchctl bootstrap".into(), "Input/output error".into()),
            I::At(path(), why()),
            I::NotZip,
            I::Zip64,
            I::ZipEmpty,
            I::ZipBroken,
            I::ZipShort,
            I::ZipOutside("x/y".into()),
            I::ZipLink("Floe.app/l".into()),
            I::NoAppProgram,
            I::DownloadLink(path()),
            I::NoRole,
            I::NotSetUp("--server is required".into()),
        ]);
        for e in &all {
            match e {
                I::Make(..)
                | I::Remove(..)
                | I::System(_)
                | I::NoProgram(_)
                | I::NoFolder
                | I::AskQuit(_)
                | I::DidNotQuit
                | I::Spawn(..)
                | I::EndedAtOnce(..)
                | I::Elevated
                | I::Unsupported
                | I::RegFailed
                | I::Firewall(_)
                | I::MacFirewall(_)
                | I::Helper(_)
                | I::Tool(..)
                | I::At(..)
                | I::NotZip
                | I::Zip64
                | I::ZipEmpty
                | I::ZipBroken
                | I::ZipShort
                | I::ZipOutside(_)
                | I::ZipLink(_)
                | I::NoAppProgram
                | I::DownloadLink(_)
                | I::NoRole
                | I::NotSetUp(_) => {}
            }
        }
        all
    }

    /// One of each update error, and of each refused version line in one.
    fn update_errors() -> Vec<UpdateError> {
        use UpdateError as U;
        let url = || "https://example.invalid/SHA256SUMS".to_string();
        let tag = || "v0.2.0".to_string();
        let sums = vec![
            SumsError::NotUtf8,
            SumsError::NoLine(tag()),
            SumsError::Lines(2),
            SumsError::NotFirst(3),
            SumsError::BadLine("# floe".into()),
            SumsError::NotVersion("v0.2".into()),
            SumsError::TagNotVersion("x".into()),
            SumsError::Differs {
                version: "v0.1.0".into(),
                tag: tag(),
            },
        ];
        for e in &sums {
            match e {
                SumsError::NotUtf8
                | SumsError::NoLine(_)
                | SumsError::Lines(_)
                | SumsError::NotFirst(_)
                | SumsError::BadLine(_)
                | SumsError::NotVersion(_)
                | SumsError::TagNotVersion(_)
                | SumsError::Differs { .. } => {}
            }
        }
        let mut all: Vec<UpdateError> = sums.into_iter().map(|e| U::Version(tag(), e)).collect();
        all.extend([
            U::NoRelease,
            U::NoAppRelease,
            U::Get(url(), "io: failed to lookup address information".into()),
            U::Read(url(), "timeout".into()),
            U::TooLarge(url(), 1024),
            U::NoTag,
            U::NoAsset {
                tag: tag(),
                name: "floe-linux-x86_64".into(),
            },
            U::NoSig(tag()),
            U::BadSig(tag()),
            U::Managed {
                by: "Homebrew",
                update: "brew upgrade floe".into(),
            },
            U::Managed {
                by: crate::install::SYSTEM_PACKAGES,
                update: crate::install::system_packages_update("x86_64", "0.3.2"),
            },
            U::Managed {
                by: crate::install::SYSTEM_PACKAGES,
                update: crate::install::system_packages_update("aarch64", "0.3.2"),
            },
            U::Managed {
                by: crate::install::AUR_HELPER,
                update: "yay -Syu floe-kvm-bin".into(),
            },
            U::Package {
                why: PackageFailure::NoPkexec,
                command: "sudo apt-get install -y /tmp/floe-update-0a1b/floe_0.3.2_amd64.deb"
                    .into(),
            },
            U::Package {
                why: PackageFailure::Cancelled,
                command: "sudo dnf install -y /tmp/floe-update-0a1b/floe-0.3.2-1.x86_64.rpm".into(),
            },
            U::Package {
                why: PackageFailure::NotAuthorized,
                command: "sudo apt-get install -y /tmp/floe-update-0a1b/floe_0.3.2_amd64.deb"
                    .into(),
            },
            U::Package {
                why: PackageFailure::Failed("exit status: 100: E: Unable to lock".into()),
                command: "sudo apt-get install -y /tmp/floe-update-0a1b/floe_0.3.2_amd64.deb"
                    .into(),
            },
            U::Keep(
                PathBuf::from("/tmp/floe-update-0a1b/floe_0.3.2_amd64.deb"),
                "No space left on device (os error 28)".into(),
            ),
            U::NoSum("floe-linux-x86_64".into()),
            U::SumDiffers {
                name: "floe-linux-x86_64".into(),
                got: "ab".into(),
                want: "cd".into(),
            },
            U::Changed("floe_0.3.2_amd64.deb".into()),
            U::NoProgram("No such file or directory (os error 2)".into()),
            U::Replace(
                PathBuf::from("/h/floe"),
                "Permission denied (os error 13)".into(),
            ),
            U::ReplaceBundle(PathBuf::from("/A/Floe.app"), InstallError::NoAppProgram),
            U::ReadSelf(
                PathBuf::from("/h/floe"),
                "Permission denied (os error 13)".into(),
            ),
            U::NotRelease("floe-macos-aarch64".into(), Box::new(U::NoSum("x".into()))),
        ]);
        for e in &all {
            match e {
                U::NoRelease
                | U::NoAppRelease
                | U::Get(..)
                | U::Read(..)
                | U::TooLarge(..)
                | U::NoTag
                | U::NoAsset { .. }
                | U::NoSig(_)
                | U::BadSig(_)
                | U::Version(..)
                | U::Managed { .. }
                | U::Package { .. }
                | U::Keep(..)
                | U::NoSum(_)
                | U::SumDiffers { .. }
                | U::Changed(_)
                | U::NoProgram(_)
                | U::Replace(..)
                | U::ReplaceBundle(..)
                | U::ReadSelf(..)
                | U::NotRelease(..) => {}
            }
        }
        all
    }

    #[test]
    fn install_and_update_errors_are_said_in_every_language() {
        // The input helper says its own words in English too.
        let helper = |e: &InstallError| matches!(e, InstallError::Remove(_, b) if matches!(**b, InstallError::Helper(_)));
        for e in install_errors().iter().filter(|e| !helper(e)) {
            assert_eq!(install(e, Lang::En), e.to_string());
        }
        for e in update_errors() {
            assert_eq!(update(&e, Lang::En), e.to_string());
        }
        let said = install_errors()
            .iter()
            .map(|e| (format!("{e:?}"), Lang::ALL.map(|l| install(e, l))))
            .chain(
                update_errors()
                    .iter()
                    .map(|e| (format!("{e:?}"), Lang::ALL.map(|l| update(e, l)))),
            )
            .collect::<Vec<_>>();
        for (what, texts) in said {
            for (lang, t) in Lang::ALL.iter().zip(&texts).skip(1) {
                assert!(!t.trim().is_empty(), "{what} {lang:?}");
                assert_ne!(t, &texts[0], "{what} {lang:?}: as in English");
                assert!(!t.contains('{'), "{what} {lang:?}: {t}");
                assert!(
                    !t.contains("system package manager") && !t.contains("an AUR helper"),
                    "{what} {lang:?}: {t}"
                );
                assert!(!t.contains(", or "), "{what} {lang:?}: {t}");
            }
        }
        // What the system said stays after the words of the language.
        assert_eq!(
            install(
                &InstallError::Remove(
                    Part::Program,
                    Box::new(InstallError::System(
                        "Permission denied (os error 13)".into()
                    ))
                ),
                Lang::Ko
            ),
            "지우지 못함(프로그램): Permission denied (os error 13)"
        );
    }

    #[test]
    fn a_package_not_installed_gives_the_command_and_the_page_in_every_language() {
        let command = "sudo apt-get install -y /tmp/floe-update-0a1b/floe_0.3.2_amd64.deb";
        for why in [
            PackageFailure::NoPkexec,
            PackageFailure::Cancelled,
            PackageFailure::NotAuthorized,
            PackageFailure::Failed("exit status: 100".into()),
        ] {
            let e = UpdateError::Package {
                why,
                command: command.into(),
            };
            for lang in Lang::ALL {
                let t = update(&e, lang);
                assert!(t.contains(command), "{lang:?}: {t}");
                assert!(t.contains(crate::update::RELEASES_PAGE), "{lang:?}: {t}");
            }
        }
        assert_eq!(
            update(
                &UpdateError::Package {
                    why: PackageFailure::Cancelled,
                    command: command.into(),
                },
                Lang::Ko
            ),
            format!(
                "비밀번호 입력 창을 취소했습니다. 직접 설치하려면 다음 명령을 실행하세요: {command}. \
                 또는 {} 에서 내려받으세요",
                crate::update::RELEASES_PAGE
            )
        );
        assert_eq!(
            update(
                &UpdateError::Managed {
                    by: crate::install::AUR_HELPER,
                    update: "yay -Syu floe-kvm-bin".into(),
                },
                Lang::Ko
            ),
            "이 Floe 는 AUR 도우미(으)로 설치했습니다. 그쪽에서 업데이트하세요(yay -Syu floe-kvm-bin)"
        );
    }

    /// One of each copy reason the notifications take from here, every
    /// fault and every name fault among them.
    fn copy_reasons() -> Vec<Reason> {
        let why = || "Permission denied (os error 13)".to_string();
        let name = || "a.txt".to_string();
        let names = vec![
            NameFault::Empty,
            NameFault::TooLong,
            NameFault::Char {
                name: name(),
                ch: '\u{202e}',
            },
            NameFault::Absolute(name()),
            NameFault::EmptyPart(name()),
            NameFault::PartTooLong(name()),
            NameFault::PartNotAllowed {
                name: name(),
                part: "..".into(),
            },
            NameFault::Device {
                name: name(),
                part: "CON".into(),
            },
        ];
        for n in &names {
            match n {
                NameFault::Empty
                | NameFault::TooLong
                | NameFault::Char { .. }
                | NameFault::Absolute(_)
                | NameFault::EmptyPart(_)
                | NameFault::PartTooLong(_)
                | NameFault::PartNotAllowed { .. }
                | NameFault::Device { .. } => {}
            }
        }
        let mut faults: Vec<Fault> = names.into_iter().map(Fault::Name).collect();
        faults.extend([
            Fault::TooManyEntries(200_000),
            Fault::FolderWithSize {
                name: name(),
                size: 5,
            },
            Fault::Twice(name()),
            Fault::BeforeFolder(name()),
            Fault::SizeOverflow,
            Fault::TooDeep(PathBuf::from("/h/deep")),
            Fault::Listing(why()),
            Fault::Making(PathBuf::from("/h/in"), why()),
            Fault::FreeSpace(PathBuf::from("/h/in"), why()),
            Fault::Creating(name(), why()),
            Fault::Writing(name(), why()),
            Fault::NoSource(name()),
            Fault::Open("/h/a.txt".into(), why()),
            Fault::Read("/h/a.txt".into(), why()),
            Fault::Shorter {
                src: "/h/a.txt".into(),
                at: 5,
                size: 9,
            },
            Fault::AfterLast {
                index: 3,
                offset: 0,
                count: 2,
            },
            Fault::OutOfOrder {
                index: 1,
                offset: 4,
                want_index: 1,
                want_offset: 0,
            },
            Fault::PastFile {
                index: 0,
                offset: 0,
            },
            Fault::PastTotal {
                index: 0,
                offset: 0,
                total: 9,
            },
            Fault::NoFile,
            Fault::EndedShort {
                received: 5,
                total: 9,
            },
            Fault::Checksum,
            Fault::Said("disk on fire".into()),
            Fault::Said("called off".into()),
        ]);
        for f in &faults {
            match f {
                Fault::Name(_)
                | Fault::TooManyEntries(_)
                | Fault::FolderWithSize { .. }
                | Fault::Twice(_)
                | Fault::BeforeFolder(_)
                | Fault::SizeOverflow
                | Fault::TooDeep(_)
                | Fault::Listing(_)
                | Fault::Making(..)
                | Fault::FreeSpace(..)
                | Fault::Creating(..)
                | Fault::Writing(..)
                | Fault::NoSource(_)
                | Fault::Open(..)
                | Fault::Read(..)
                | Fault::Shorter { .. }
                | Fault::AfterLast { .. }
                | Fault::OutOfOrder { .. }
                | Fault::PastFile { .. }
                | Fault::PastTotal { .. }
                | Fault::NoFile
                | Fault::EndedShort { .. }
                | Fault::Checksum
                | Fault::Said(_) => {}
            }
        }
        let mut all = vec![
            Reason::CopiesAtOnce,
            Reason::EntriesAtOnce,
            Reason::NamesAtOnce,
            Reason::NothingToSend,
            Reason::AdminInFront,
        ];
        all.extend(faults.into_iter().map(Reason::Failed));
        all
    }

    #[test]
    fn copy_reasons_are_said_in_every_language() {
        for why in copy_reasons() {
            let texts = Lang::ALL.map(|l| copy_reason(&why, l));
            for (lang, t) in Lang::ALL.iter().zip(&texts).skip(1) {
                assert!(!t.trim().is_empty(), "{why:?} {lang:?}");
                assert_ne!(t, &texts[0], "{why:?} {lang:?}: as in English");
                assert!(
                    !t.contains("{a}") && !t.contains("{b}"),
                    "{why:?} {lang:?}: {t}"
                );
            }
        }
        assert_eq!(
            copy_reason(
                &Reason::Failed(Fault::Writing(
                    "a.txt".into(),
                    "No space left on device (os error 28)".into()
                )),
                Lang::Ko
            ),
            "파일에 쓰지 못했습니다(\"a.txt\"): No space left on device (os error 28)."
        );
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
                for b in ["{a}", "{b}", "{c}"] {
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
    fn the_settings_window_says_what_the_log_says_of_a_firewall_blocking_all() {
        let log = crate::install::MAC_BLOCKS_ALL;
        let en = E::MacFirewallBlocksAll.text(Lang::En);
        assert_eq!(en, format!("The{}", log.strip_prefix("the").unwrap()));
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
