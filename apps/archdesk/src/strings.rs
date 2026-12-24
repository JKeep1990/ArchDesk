//! UI string table (English / Russian). The language follows `[ui] language`
//! in `ArchDesk.toml`; `auto` = the Windows UI language.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    En,
    Ru,
}

static LANG: AtomicU8 = AtomicU8::new(0);

/// Chooses the UI language from the config value and the system language.
pub fn resolve(config: &str, system_is_russian: bool) -> Lang {
    match config.to_ascii_lowercase().as_str() {
        "ru" => Lang::Ru,
        "en" => Lang::En,
        _ if system_is_russian => Lang::Ru,
        _ => Lang::En,
    }
}

pub fn set_lang(l: Lang) {
    LANG.store(l as u8, Ordering::Relaxed);
}

pub fn lang() -> Lang {
    if LANG.load(Ordering::Relaxed) == Lang::Ru as u8 {
        Lang::Ru
    } else {
        Lang::En
    }
}

/// Demo names for `--ui-snapshot` views in the current language: the English
/// name as given, its Russian counterpart under `Lang::Ru` (unknown names stay).
pub fn demo_name(en: &'static str) -> &'static str {
    if lang() != Lang::Ru {
        return en;
    }
    match en {
        "Anna Petrova" => "Анна Петрова",
        "Bob" => "Борис",
        "Office PC" => "Офисный ПК",
        "Anna, Bob" => "Анна, Борис",
        "Report.docx - Word" => "Отчёт.docx - Word",
        _ => en,
    }
}

/// Why a session ended, in the current language: the session engine reports
/// English text. An unknown reason is shown as it came.
pub fn end_reason(why: &str) -> String {
    match lang() {
        Lang::En => why.to_owned(),
        Lang::Ru => reason_ru(why),
    }
}

fn reason_ru(why: &str) -> String {
    let w = why.to_ascii_lowercase();
    let has = |k: &str| w.contains(k);
    let ru = if w == "closed" {
        "закрыт"
    } else if has("closed by the remote side") {
        "его закрыли на том ПК"
    } else if has("connection lost") {
        "связь потеряна"
    } else if has("no network path") {
        "нет пути до того ПК (ни напрямую, ни через сервер)"
    } else if has("too many wrong passwords") {
        "слишком много неверных паролей"
    } else if has("wrong password") {
        "неверный пароль"
    } else if has("declined") {
        "запрос отклонили"
    } else if has("did not answer") || has("timed out") {
        "нет ответа"
    } else if has("busy") {
        "тот ПК занят другим сеансом"
    } else {
        return match why.strip_prefix("screen capture failed: ") {
            Some(e) => format!("не удалось захватить экран: {e}"),
            None => why.to_owned(),
        };
    };
    ru.to_owned()
}

/// Translated text of `s` in the current language.
pub fn tr(s: S) -> &'static str {
    s.text(lang())
}

/// [`tr`] with `{0}`, `{1}` placeholders replaced.
pub fn trf(s: S, args: &[&str]) -> String {
    let mut out = tr(s).to_owned();
    for (i, a) in args.iter().enumerate() {
        out = out.replace(&format!("{{{i}}}"), a);
    }
    out
}

macro_rules! strings {
    ($($k:ident => $en:expr, $ru:expr;)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum S { $($k),* }
        impl S {
            #[cfg(test)]
            pub const ALL: &'static [S] = &[$(S::$k),*];
            pub fn text(self, lang: Lang) -> &'static str {
                match lang {
                    Lang::En => match self { $(S::$k => $en),* },
                    Lang::Ru => match self { $(S::$k => $ru),* },
                }
            }
        }
    };
}

strings! {
    // Main window
    YourId => "Your ID", "Ваш ID";
    Copy => "Copy", "Копировать";
    TempPassword => "Temporary password", "Временный пароль";
    NewPassword => "New", "Новый";
    RemoteId => "Remote ID", "ID удалённого ПК";
    Connect => "Connect", "Подключиться";
    AddressBook => "Address book", "Адресная книга";
    ShowRecent => "Recent", "Недавние";
    ColName => "Name", "Имя";
    Never => "never", "никогда";
    JustNow => "just now", "только что";
    AgoMin => "{0} min ago", "{0} мин назад";
    AgoHour => "{0} h ago", "{0} ч назад";
    AgoDay => "{0} d ago", "{0} дн. назад";
    Name => "Name", "Имя";
    Rename => "Rename", "Переименовать";
    Remove => "Remove", "Удалить";
    NoId => "— — —", "— — —";
    StatusNoServer => "Server is not set: Settings → General", "Сервер не задан: Настройки → Общие";
    StatusOnline => "Online", "В сети";
    Connecting => "Connecting to {0}…", "Подключение к {0}…";
    ConnectFailed => "Could not connect to {0}: {1}", "Не удалось подключиться к {0}: {1}";
    NotOnline => "Not connected to the server yet", "Ещё нет связи с сервером";
    InvalidId => "Invalid ID: {0}", "Неверный ID: {0}";
    // Tooltips
    TipLanguage => "Interface language; “System default” follows Windows.", "Язык интерфейса; «Как в системе» — по Windows.";
    TipTheme => "Auto follows the Windows light/dark setting.", "«Авто» — как светлая/тёмная тема Windows.";
    TipAccent => "Colour of buttons, links and highlights.", "Цвет кнопок, ссылок и выделения.";
    TipSoon => "Not available yet.", "Пока недоступно.";
    TipLog => "How much detail goes to the log file.", "Подробность журнала в файле.";
    TipMode => "Auto adapts to the network; Manual uses the values below.", "«Авто» подстраивается под сеть; «Ручной» — значения ниже.";
    TipBitrate => "Video data rate: higher is sharper but needs more bandwidth.", "Поток видео: выше — чётче, но нужна быстрее сеть.";
    TipFps => "Upper limit of frames per second.", "Верхний предел кадров в секунду.";
    TipRes => "Downscales the remote screen above this height.", "Уменьшает удалённый экран выше этой высоты.";
    TipCodec => "H.264 is efficient; Tiles keeps text lossless.", "H.264 экономнее; тайлы передают текст без потерь.";
    TipEncoder => "Hardware uses the GPU; Software works everywhere.", "Аппаратный — через видеокарту; программный — везде.";
    TipP2p => "Direct connection between the PCs when the network allows it.", "Прямая связь между ПК, если сеть позволяет.";
    TipServer => "Address of the ArchDesk signaling server.", "Адрес сервера сигналинга ArchDesk.";
    TipShare => "Lets the controller hear this PC.", "Контроллер слышит звук этого ПК.";
    TipRecv => "Hear the remote PC when you connect to it.", "Слышать удалённый ПК при подключении к нему.";
    TipMicAllow => "Controllers may talk through this PC's speakers.", "Контроллер может говорить через динамики этого ПК.";
    TipAudioKbps => "Quality of the sound sent from this PC.", "Качество звука, отправляемого с этого ПК.";
    TipSpeakers => "Device that plays the remote sound.", "Устройство для звука удалённого ПК.";
    TipMicDev => "Microphone used when you talk to the remote PC.", "Микрофон для разговора с удалённым ПК.";
    TipPerm => "What a connected controller may do: allow, ask every time or deny.", "Что может подключившийся: разрешить, спрашивать каждый раз или запретить.";
    TipPermPw => "Lets trusted devices in without asking; at least 10 characters.", "Пускает доверенные устройства без вопроса; от 10 символов.";
    TipUaRemove => "Removes the service; then someone must be at this PC.", "Удаляет службу; дальше нужен человек у этого ПК.";
    TipUaAllow => "Trusted devices connect with the permanent password, no dialog.", "Доверенные устройства входят по постоянному паролю без диалога.";
    TipUaNotify => "Shows a notification on this PC when such a session starts.", "Показывает уведомление на этом ПК при начале такого сеанса.";
    TipUaCurtain => "Keeps the local monitors black during the session.", "Держит мониторы этого ПК чёрными во время сеанса.";
    TipUaRdp => "Moves a disconnected Remote Desktop session to the screen.", "Переносит отключённый сеанс удалённого рабочего стола на экран.";
    TipTrusted => "Devices allowed without the consent dialog.", "Устройства, которых пускают без диалога согласия.";
    TipAudit => "Who connected to this PC and when.", "Кто и когда подключался к этому ПК.";
    TipClipSync => "Copy and paste between the PCs.", "Копирование и вставка между ПК.";
    TipClipSend => "Your clipboard goes to the remote PC.", "Ваш буфер обмена уходит на удалённый ПК.";
    TipClipRecv => "The remote clipboard comes to this PC.", "Буфер удалённого ПК приходит на этот ПК.";
    TipClipMax => "Larger clipboard items are not synchronized.", "Более крупное содержимое буфера не синхронизируется.";
    TipDownload => "Where received files are saved.", "Куда сохраняются полученные файлы.";
    TipSpeed => "Caps file transfers so the session stays smooth.", "Ограничивает передачу файлов, чтобы сеанс не тормозил.";
    TipConflict => "What to do when a file already exists.", "Что делать, если файл уже существует.";
    TipDataDir => "Settings, address book and logs are stored here.", "Здесь хранятся настройки, адресная книга и журналы.";
    TipStatus => "Connection of this PC to the ArchDesk server.", "Связь этого ПК с сервером ArchDesk.";
    TipUaToggle => "Unattended access through the service; opens Settings.", "Постоянный доступ через службу; открывает настройки.";
    TipRemoteId => "9-digit ID shown on the remote PC; paste works.", "ID из 9 цифр с удалённого ПК; можно вставить.";
    TipRemotePw => "Password shown on the remote PC.", "Пароль, показанный на удалённом ПК.";
    TipConnect => "Connect (Enter).", "Подключиться (Enter).";
    TipViewOnly => "Watch the screen without controlling it.", "Смотреть экран, не управляя им.";
    TipQuality => "Starting quality; change it later in the session toolbar.", "Начальное качество; позже меняется в панели сеанса.";
    TipCard => "Double-click to connect, right-click for more.", "Двойной щелчок — подключиться, правый — ещё действия.";
    // Dependencies (why a control is disabled)
    DepManual => "Set by the quality mode; choose Manual to change it.", "Задаётся режимом качества; выберите «Ручной».";
    DepShare => "Turn on “Send this PC's sound” first.", "Сначала включите «Передавать звук этого ПК».";
    DepRecv => "Turn on “Play the remote PC's sound” first.", "Сначала включите «Звук удалённого ПК».";
    DepMic => "The controller's microphone is denied.", "Микрофон контроллера запрещён.";
    DepUa => "Turn on unattended sessions first.", "Сначала включите сеансы без присутствия.";
    DepFiles => "File transfer is denied in Permissions.", "Передача файлов запрещена в «Разрешениях».";
    DepClip => "Turn on clipboard sync first.", "Сначала включите синхронизацию буфера.";
    EffectiveValue => "By the mode: {0} Mbit/s", "По режиму: {0} Мбит/с";
    ErrOffline =>"The remote PC is offline", "Удалённый ПК не в сети";
    ErrOfflineHint => "Check that ArchDesk runs there and has Internet.", "Проверьте, что там запущен ArchDesk и есть Интернет.";
    ErrNotFound => "ID not found", "ID не найден";
    ErrNotFoundHint => "Check the 9-digit ID.", "Проверьте ID из 9 цифр.";
    ErrPassword => "Wrong password", "Неверный пароль";
    ErrPasswordHint => "Enter the password shown on the remote PC.", "Введите пароль, показанный на удалённом ПК.";
    ErrDeclined => "Declined by the remote user", "Отклонено удалённым пользователем";
    ErrDeclinedHint => "Ask them to accept the request.", "Попросите принять запрос.";
    ErrConsentTimeout => "No answer from the remote user", "Удалённый пользователь не ответил";
    ErrConsentTimeoutHint => "Nobody confirmed the request in time.", "Запрос никто не подтвердил вовремя.";
    ErrBusy => "The remote PC is busy", "Удалённый ПК занят";
    ErrBusyHint => "Another session is in progress there.", "Там уже идёт другой сеанс.";
    ErrRateLimited => "Too many attempts", "Слишком много попыток";
    TryAgainIn => "Try again in {0} s", "Повторите через {0} с";
    ErrSignalLost => "Connection to the server lost", "Связь с сервером потеряна";
    ErrSignalLostHint => "ArchDesk reconnects automatically.", "ArchDesk переподключится сам.";
    ErrUnreachable => "Server unreachable", "Сервер недоступен";
    ErrUnreachableHint => "Check the Internet connection.", "Проверьте подключение к Интернету.";
    ErrVersion => "Incompatible versions", "Несовместимые версии";
    ErrVersionHint => "Update ArchDesk on both PCs.", "Обновите ArchDesk на обоих ПК.";
    ErrTimeout => "No response", "Нет ответа";
    ErrTimeoutHint => "The connection attempt timed out.", "Время ожидания подключения истекло.";
    ErrNotOnline => "Not connected to the server", "Нет связи с сервером";
    ErrNotOnlineHint => "Wait until the status shows Online.", "Дождитесь статуса «В сети».";
    ErrCancelled => "Cancelled", "Отменено";
    ErrCancelledHint => "The connection attempt was cancelled.", "Попытка подключения отменена.";
    ErrOther => "Could not connect", "Не удалось подключиться";
    RetryBtn => "Retry", "Повторить";
    StatusRetrying => "No network · retry in {0} s", "Нет сети · повтор через {0} с";
    StatusGaveUp => "No network", "Нет сети";
    BannerRetrying => "{0} Retrying in {1} s.", "{0} Повтор через {1} с.";
    BannerGaveUp => "{0} Automatic retries stopped.", "{0} Автоповтор остановлен.";
    CopyHint =>"Click to copy", "Нажмите, чтобы скопировать";
    CopiedShort => "Copied", "Скопировано";
    ShowPassword => "Show password", "Показать пароль";
    HidePassword => "Hide password", "Скрыть пароль";
    StatusConnectingShort => "Connecting…", "Подключение…";
    StatusNoServerShort => "Server not set", "Сервер не задан";
    StatusOfflineShort => "No connection to the server", "Нет связи с сервером";
    StatusService => "Online via the service", "В сети через службу";
    Unattended => "Unattended access", "Постоянный доступ";
    SvcNotInstalled => "Service: not set up", "Служба: не настроена";
    SvcRunning => "Service: running", "Служба: запущена";
    SvcStopped => "Service: stopped", "Служба: остановлена";
    Configure => "Set up…", "Настроить…";
    SettingsTip => "Settings", "Настройки";
    LangCode => "EN", "RU";
    PasswordPlaceholder => "Password shown on the remote PC", "Пароль с удалённого ПК";
    CancelConnecting => "Connecting… Cancel", "Подключение… Отменить";
    QualityLabel => "Quality", "Качество";
    AddToBook => "Add the ID to the address book", "Добавить ID в адресную книгу";
    EmptyBook => "Add your first PC", "Добавьте первый ПК";
    EmptyBookHint => "Type its ID above and press +", "Введите его ID выше и нажмите +";
    EmptyRecent => "No connections yet", "Подключений пока не было";
    EmptyRecentHint => "Recent sessions appear here", "Здесь появятся недавние сеансы";
    NeedId => "Enter the 9-digit ID", "Введите ID из 9 цифр";
    Favorite => "Add to favourites", "В избранное";
    Unfavorite => "Remove from favourites", "Убрать из избранного";
    ConnectViewOnly => "Connect (view only)", "Подключиться (только просмотр)";
    Soon => "soon", "скоро";
    // Settings
    SettingsTitle => "ArchDesk settings", "Настройки ArchDesk";
    TabGeneral => "General", "Общие";
    TabQuality => "Quality / network", "Качество / сеть";
    TabAudio => "Audio", "Звук";
    TabPermissions => "Permissions", "Разрешения";
    TabSecurity => "Security", "Безопасность";
    TabFiles => "Files / clipboard", "Файлы / буфер";
    TabAbout => "About", "О программе";
    Cancel => "Cancel", "Отмена";
    Language => "Language", "Язык";
    LangAuto => "System default", "Как в системе";
    LogLevel => "Log level", "Уровень журнала";
    QualityMode => "Quality mode", "Режим качества";
    ModeAuto => "Auto", "Авто";
    ModeSpeed => "Speed", "Скорость";
    ModeBalance => "Balance", "Баланс";
    ModeQuality => "Quality", "Качество";
    ModeManual => "Manual", "Ручной";
    Fps => "Max FPS", "Макс. FPS";
    ResCap => "Resolution limit", "Предел разрешения";
    Native => "Native", "Исходное";
    Codec => "Codec", "Кодек";
    Encoder => "Encoder", "Энкодер";
    Speakers => "Speakers", "Динамики";
    DefaultDevice => "Default device", "Устройство по умолчанию";
    PermIntro => "When someone connects to this PC:", "Когда к этому ПК подключаются:";
    PermInput => "Mouse and keyboard", "Мышь и клавиатура";
    PermClipboard => "Clipboard", "Буфер обмена";
    PermFiles => "File transfer", "Передача файлов";
    PermAudio => "Sound from this PC", "Звук с этого ПК";
    PermMic => "Controller microphone", "Микрофон контроллера";
    PermChat => "Chat", "Чат";
    PermPassword => "Permanent password", "Постоянный пароль";
    ServiceOwnsId => "Unattended access service is running: this PC is online through the service (this window does not go online)", "Служба неконтролируемого доступа запущена: ПК в сети через службу (это окно в сеть не выходит)";
    UaPwHint => "(≥ 10 characters; empty = keep)", "(≥ 10 символов; пусто = не менять)";
    UaNoPassword => "Set a permanent password (at least 10 characters) first.", "Сначала задайте постоянный пароль (не меньше 10 символов).";
    UaDevices => "Trusted devices with a pinned key: {0}\r\n\r\nOnly these devices can connect without anyone at this PC, and only with the permanent password. Add a device by connecting from it once and ticking “Always allow this device”.\r\n\r\nContinue?", "Доверенных устройств с закреплённым ключом: {0}\r\n\r\nТолько они смогут подключаться без человека у ПК, и только с постоянным паролем. Устройство добавляется галочкой «Всегда разрешать этому устройству» при обычном подключении.\r\n\r\nПродолжить?";
    UaDevicesPw => "Trusted devices with a pinned key: {0}\r\n\r\nWARNING: “New devices by password” is on. Anyone who knows this PC's ID and the permanent password can connect without anyone at this PC.\r\n\r\nContinue?", "Доверенных устройств с закреплённым ключом: {0}\r\n\r\nВНИМАНИЕ: включён вход новых устройств по паролю. Любой, кто знает ID этого ПК и постоянный пароль, сможет подключиться без человека у ПК.\r\n\r\nПродолжить?";
    UaSas => "Allow the controller to send Ctrl+Alt+Del?\r\n\r\nThis sets the Windows policy SoftwareSASGeneration (services may simulate the secure attention sequence) while unattended access is installed; it is restored on removal.", "Разрешить контроллеру отправлять Ctrl+Alt+Del?\r\n\r\nБудет установлена политика Windows SoftwareSASGeneration (службы могут имитировать Ctrl+Alt+Del), пока установлен неконтролируемый доступ; при удалении она восстанавливается.";
    UaDone => "Result:\r\n\r\n{0}", "Результат:\r\n\r\n{0}";
    UaRevokeAsk => "Remove ALL trusted devices? Active unattended sessions end immediately.", "Удалить ВСЕ доверенные устройства? Активные сеансы без присутствия завершатся сразу.";
    UaNoAudit => "The audit log is empty.", "Журнал подключений пуст.";    ClipSync => "Synchronize the clipboard", "Синхронизировать буфер обмена";
    ClipMax => "Clipboard limit, MB", "Лимит буфера, МБ";
    SpeedLimit => "File speed limit, KB/s (0 = none)", "Лимит скорости файлов, КБ/с (0 = нет)";
    Conflict => "If the file exists", "Если файл существует";
    ConflictAsk => "Ask", "Спросить";
    ConflictRename => "Rename", "Переименовать";
    ConflictOverwrite => "Overwrite", "Перезаписать";
    ConflictSkip => "Skip", "Пропустить";
    ConflictResume => "Resume", "Докачать";
    SecInterface => "Interface", "Интерфейс";
    SecSystem => "System", "Система";
    SecDiagnostics => "Diagnostics", "Диагностика";
    SecVideo => "Video", "Видео";
    SecNetwork => "Network", "Сеть";
    SecTrusted => "Trusted devices", "Доверенные устройства";
    Theme => "Theme", "Тема оформления";
    ThemeLight => "Light", "Светлая";
    ThemeDark => "Dark", "Тёмная";
    AccentColor => "Accent colour", "Акцентный цвет";
    Autostart => "Start with Windows", "Запуск вместе с Windows";
    AutostartDesc => "Start ArchDesk when you sign in", "Запускать при входе в систему";
    ToTray => "Close to the tray", "Сворачивать в трей";
    ToTrayDesc => "Closing or minimising keeps ArchDesk online in the notification area", "Закрытие или сворачивание оставляет ArchDesk в сети в области уведомлений";
    Updates => "Updates", "Обновления";
    BitrateShort => "Bitrate", "Битрейт";
    Mbps => "{0} Mbit/s", "{0} Мбит/с";
    P2p => "Direct connection (P2P)", "Прямое подключение (P2P)";
    P2pDesc => "Off: always through the relay server", "Выкл.: всегда через сервер-ретранслятор";
    P2pOff => "Off", "Выкл.";
    ServerShort => "Signaling server", "Сервер сигналинга";
    ServerDesc => "Empty: this PC stays offline", "Пусто: ПК не выходит в сеть";
    ServerOfficial => "Official server", "Официальный сервер";
    ServerOwnDesc => "Only for your own server", "Только для своего сервера";
    TipServerOfficial => "Empty: the official ArchDesk server. Enter an address only to use your own server; clear it to return to the official one.", "Пусто: официальный сервер ArchDesk. Адрес вводите только для своего сервера; очистите поле, чтобы вернуться к официальному.";
    RecvSoundShort => "Play the remote PC's sound", "Звук удалённого ПК";
    RecvSoundDesc => "When I connect to another PC", "Когда я подключаюсь к другому ПК";
    MicAllowShort => "Allow the controller's microphone", "Микрофон контроллера";
    MicAllowDesc => "Switched on per session in the tray", "Включается на сеанс в меню трея";
    AudioBitrateShort => "Sound bitrate", "Битрейт звука";
    LevelMeter => "Level meter", "Индикатор уровня";
    LevelMeterDesc => "Live while this tab is open (the microphone is opened for it)", "Работает, пока открыта эта вкладка (для него включается микрофон)";
    MeterMic => "Mic", "Микрофон";
    MeterSpeakers => "Speakers", "Динамики";
    TipLevelMeter => "Speak or play something to check the selected devices; the bar turns amber close to clipping", "Скажите что-нибудь или включите звук, чтобы проверить выбранные устройства; полоса желтеет у предела";
    AllowShort => "Allow", "Разрешить";
    AskShort => "Ask", "Спросить";
    DenyShort => "Deny", "Запретить";
    PermFootnote => "Changes apply to the next connection.", "Изменения применяются при следующем подключении.";
    UaStatus => "Unattended service", "Служба постоянного доступа";
    UaRemove => "Remove the service", "Удалить службу";
    UaAllowShort => "Allow unattended sessions", "Сеансы без присутствия";
    UaAllowDesc => "Trusted devices with the permanent password", "Доверенные устройства с постоянным паролем";
    UaPwOnlyShort => "New devices by password", "Новые устройства по паролю";
    UaPwOnlyDesc => "The permanent password alone is enough", "Достаточно постоянного пароля";
    TipUaPwOnly => "Warning: anyone who knows the ID and the permanent password can connect. The device is then remembered as trusted. Applies when the service is turned on again.", "Внимание: подключится любой, кто знает ID и постоянный пароль. Устройство запоминается как доверенное. Действует после повторного включения службы.";
    UaNotifyShort => "Notify the local user", "Уведомлять пользователя ПК";
    UaNotifyDesc => "When an unattended session starts", "О начале сеанса без присутствия";
    UaCurtainShort => "Privacy curtain", "Шторка приватности";
    UaCurtainDesc => "Black local screen during unattended sessions", "Чёрный экран ПК во время сеанса";
    UaRdpShort => "Move RDP to the console", "Переводить RDP на консоль";
    UaRdpDesc => "Only a disconnected RDP session", "Только отключённый RDP-сеанс";
    TrustedDevices => "Trusted devices", "Доверенные устройства";
    RevokeAll => "Revoke all", "Отозвать все";
    TrustedCount => "Pinned devices: {0}", "Закреплённых устройств: {0}";
    AuditLog => "Connection log", "Журнал подключений";
    Open => "Open", "Открыть";
    Lockout => "Lock after wrong passwords", "Блокировка при неверных паролях";
    ClipSendShort => "Send my clipboard", "Отправлять мой буфер";
    ClipRecvShort => "Receive the remote clipboard", "Получать удалённый буфер";
    DownloadDirShort => "Download folder", "Папка загрузок";
    DownloadsDefault => "Downloads", "Загрузки";
    DownloadDirDesc => "Empty: the Downloads folder", "Пусто: папка «Загрузки»";
    SpeedShort => "File speed limit", "Лимит скорости файлов";
    SpeedDesc => "KB/s, 0 = no limit", "КБ/с, 0 — без лимита";
    AboutVersion => "Version", "Версия";
    AboutProtocol => "Protocol", "Протокол";
    AboutData => "Data folder", "Папка данных";
    DiagReport => "Diagnostics report", "Отчёт диагностики";
    NetCheck => "Network check", "Проверка сети";
    Run => "Run", "Запустить";
    Licenses => "Licenses", "Лицензии";
    AutoSaved => "Changes apply and are saved at once", "Изменения применяются и сохраняются сразу";
    NextSession => "Applies to new sessions", "Для новых сеансов";
    Close => "Close", "Закрыть";
    ThemeToggle => "Light / dark theme", "Светлая / тёмная тема";
    Tiles => "Tiles", "Тайлы";
    Hardware => "Hardware", "Аппаратный";
    Software => "Software", "Программный";
    SvcStatusNotInstalled => "Unattended access: not installed", "Постоянный доступ: не установлен";
    SvcStatusLine => "Service {0}: {1}", "Служба {0}: {1}";
    SvcImage => "Program: {0}", "Программа: {0}";
    SvcMissing => "Warning: {0} is missing; install the service again", "Внимание: нет файла {0}; установите службу заново";
    SvcDiffers => "Note: the installed program differs from this one (install the service again to update)", "Примечание: установленная программа отличается от этой (переустановите службу для обновления)";
    SvcSasPolicy => "Ctrl+Alt+Del policy (SoftwareSASGeneration): {0}", "Политика Ctrl+Alt+Del (SoftwareSASGeneration): {0}";
    SvcNotSet => "not set", "не задана";
    SvcStateRunning => "running", "запущена";
    SvcStateStopped => "stopped", "остановлена";
    SvcStateStarting => "starting", "запускается";
    SvcStateStopping => "stopping", "останавливается";
    SvcStateUnknown => "unknown", "неизвестно";
    SaveFailed => "Could not save the settings: {0}", "Не удалось сохранить настройки: {0}";
    BadNumber => "Invalid number in “{0}”", "Неверное число в поле «{0}»";
    // Consent / session
    ConsentTitle => "ArchDesk — incoming connection", "ArchDesk — входящее подключение";
    Password => "Password", "Пароль";
    SessionActive => "Session with {0}: {1}", "Сеанс с {0}: {1}";
    SessionEnded => "Session with {0} ended: {1}", "Сеанс с {0} завершён: {1}";
    IncomingSession => "{0} is connected to this PC", "{0} подключён к этому ПК";
    // Chat / files (M7)
    You => "You", "Вы";
    Error => "Error", "Ошибка";
    ChatTitle => "Chat — {0}", "Чат — {0}";
    FmThisPc => "This PC", "Этот ПК";
    FmRemotePc => "Remote PC", "Удалённый ПК";
    FmDrives => "Drives", "Диски";
    FmUp => "Up one level (Backspace)", "Вверх на уровень (Backspace)";
    FmRefresh => "Refresh (F5)", "Обновить (F5)";
    FmViewTip => "Compact rows", "Компактные строки";
    FmSend => "Send", "Отправить";
    FmReceive => "Download", "Скачать";
    FmOpen => "Open", "Открыть";
    FmTransfers => "Transfers", "Передачи";
    FmClearDone => "Clear finished", "Убрать завершённые";
    FmNoTransfers => "No transfers yet: drag files between the panes", "Передач пока нет: перетащите файлы между панелями";
    FmDropSend => "Drop to send to the remote PC", "Отпустите, чтобы отправить на удалённый ПК";
    FmDropRecv => "Drop to download here", "Отпустите, чтобы скачать сюда";
    FmFree => "{0} free of {1}", "свободно {0} из {1}";
    FmLeft => "{0} left", "осталось {0}";
    FmConflictTitle => "Files already exist", "Файлы уже существуют";
    FmExistsShort => "{0} item(s) already exist in the destination folder.", "В папке назначения уже есть элементов: {0}.";
    FmKeepBothShort => "Keep both", "Оставить оба";
    FmDeleteTitle => "Delete?", "Удалить?";
    FmEditPath => "Click to type a path", "Нажмите, чтобы ввести путь";
    FmReceivedT => "File received", "Файл получен";
    FmSentT => "File sent", "Файл отправлен";
    FmFailedT => "Transfer failed", "Передача не удалась";
    FmTitle => "Files — {0}", "Файлы — {0}";
    FmSize => "Size", "Размер";
    FmModified => "Modified", "Изменён";
    FmNewFolder => "New folder", "Новая папка";
    FmNewFolderName => "New folder", "Новая папка";
    FmConflictAsk => "If exists: ask", "Если есть: спросить";
    FmKeepBoth => "Keep both (rename)", "Оставить оба (переименовать)";
    FmPause => "Pause", "Пауза";
    FmResume => "Resume", "Продолжить";
    FmPaused => "paused", "пауза";
    FmDone => "done", "готово";
    FmConfirmDelete => "Delete {0} item(s)? Folders are deleted with their contents.", "Удалить {0} элемент(ов)? Папки удаляются вместе с содержимым.";
    FmConfirmRecycle => "Move {0} item(s) to the Recycle Bin?", "Переместить {0} элемент(ов) в корзину?";
    TrayChat => "Chat…", "Чат…";
    TrayAllowClipboardRich => "Allow clipboard images and files", "Разрешить изображения и файлы в буфере";
    TrayAllowFiles => "Allow file transfer", "Разрешить передачу файлов";
    ErrFirstConn => "First connection to this PC", "Первое подключение к этому ПК";
    ErrFirstConnHint => "Enter its password once. Later connections will work without one.", "Введите его пароль один раз. Дальше подключение будет работать без пароля.";
    ErrPwRequired => "Password required", "Нужен пароль";
    ErrPwRequiredHint => "This PC does not allow connecting without a password. Enter the password shown on it.", "Этот ПК не разрешает подключение без пароля. Введите пароль, показанный на нём.";
    ErrHostKey => "This PC's identity has changed", "Идентичность этого ПК изменилась";
    ErrHostKeyHint => "Its key differs from the remembered one, which can mean impersonation. If ArchDesk was reinstalled there, forget the old key and connect with the password.", "Его ключ отличается от запомненного — это может означать подмену. Если ArchDesk там переустановили, забудьте старый ключ и подключитесь с паролем.";
    NeedPasswordOnce => "Enter the password once", "Введите пароль один раз";
    FirstConnCli => "First connection to this PC: give its password once with --password <password>. Later connections will work without one.", "Первое подключение к этому ПК: один раз укажите пароль через --password <пароль>. Дальше подключение будет работать без пароля.";
    DiagReportDesc => "Versions, graphics, relay nodes and the log tail, secrets removed: copied to the clipboard", "Версии, графика, ретрансляторы и конец журнала без секретов: копируется в буфер обмена";
    UpdBannerAvailable => "Update available: {0}", "Доступно обновление {0}";
    UpdGo => "Update", "Обновить";
    UpdRestart => "Restart", "Перезапустить";
    UpdBusy => "finish the session or call first", "сначала завершите сеанс или звонок";
    TipUpdBusy => "Updating restarts ArchDesk: finish the remote session or call first", "Обновление перезапускает ArchDesk: сначала завершите удалённый сеанс или звонок";
    UpdDownloading => "Downloading update {0}… {1} %", "Загрузка обновления {0}… {1} %";
    UpdDownloadingN => "Downloading update {0}…", "Загрузка обновления {0}…";
    UpdVerifying => "Verifying update {0}…", "Проверка обновления {0}…";
    UpdReady => "Update {0} is downloaded and verified", "Обновление {0} загружено и проверено";
    UpdInstalling => "Installing {0}: ArchDesk restarts…", "Установка {0}: ArchDesk перезапускается…";
    UpdFailed => "Update failed: {0}", "Обновление не удалось: {0}";
    UpdDone => "Updated to {0}", "Обновлено до {0}";
    UpdSvcOld => "The service stayed on the old version", "Служба осталась на старой версии";
    UpdSvcOldWhy => "The service stayed on the old version: {0}", "Служба осталась на старой версии: {0}";
    UpdSvcRetry => "Update the service", "Обновить службу";
    UpdSvcRetryDesc => "Installs this version into the service (administrator prompt); the ID is kept", "Ставит эту версию в службу (запрос администратора); ID сохраняется";
    UpdOpenSettings => "Settings", "Настройки";
    UpdDismiss => "Hide", "Скрыть";
    UpdCheckBtn => "Check for updates", "Проверить обновления";
    UpdChecking => "Checking…", "Проверка…";
    UpdLastCheck => "Last check: {0}", "Последняя проверка: {0}";
    UpdAvailableShort => "version {0} is available", "доступна версия {0}";
    UpdUpToDateShort => "up to date", "установлена последняя версия";
    UpdAuto => "Check automatically", "Проверять автоматически";
    UpdAutoDesc => "At start and once a day while ArchDesk runs", "При запуске и раз в сутки, пока ArchDesk работает";
    UpdNoKey => "This build has no update key: updates are off", "В этой сборке нет ключа обновлений: обновления отключены";
    UpdBadKey => "The update key built into this exe is damaged: updates are off", "Ключ обновлений в этой сборке повреждён: обновления отключены";
    UpdNoSource => "No update source: set the signaling server (or [updates] manifest_url)", "Нет источника обновлений: задайте сервер сигналинга (или [updates] manifest_url)";
    UpdErrNet => "no connection to the update server ({0})", "нет связи с сервером обновлений ({0})";
    UpdErrManifest => "the update description is not trusted ({0})", "описанию обновления нельзя доверять ({0})";
    UpdErrHost => "the download is not on the update server", "файл обновления лежит не на сервере обновлений";
    UpdErrHash => "the downloaded file is damaged (checksum mismatch); it was deleted", "загруженный файл повреждён (контрольная сумма не совпала); он удалён";
    UpdErrSize => "the downloaded file has the wrong size; it was deleted", "у загруженного файла неверный размер; он удалён";
    UpdErrTooLarge => "the download is too large", "файл обновления слишком большой";
    UpdErrNotWritable => "no write access to {0}: replace ArchDesk.exe by hand", "нет прав на запись в {0}: замените ArchDesk.exe вручную";
    UpdErrInstall => "the file could not be replaced ({0})", "не удалось заменить файл ({0})";
    UpdErrNoAck => "the new version did not start; the old one was restored", "новая версия не запустилась; восстановлена прежняя";
    UpdErrFile => "the download could not be saved ({0})", "не удалось сохранить загрузку ({0})";
    TipConsentViewOnly => "Click to allow watching only: the remote side cannot use mouse or keyboard", "Нажмите, чтобы разрешить только просмотр: удалённая сторона не сможет управлять мышью и клавиатурой";
    Presence => "Visible to my contacts", "Виден моим контактам";
    PresenceDesc => "People who have this PC in their address book see when it is online (off: never shown)", "У кого этот ПК в адресной книге, видят, когда он в сети (выкл.: не показывается никогда)";
    TipAutostart => "Adds ArchDesk to your Windows sign-in (this user only, no admin rights); moving the exe turns it off", "Добавляет ArchDesk во вход в Windows (только для этого пользователя, без прав администратора); перенос exe отключает";
    TipUpdates => "Asks our server for a newer version; only a description signed with the key built into this exe is trusted, and nothing older than this version is ever offered", "Спрашивает у нашего сервера новую версию; доверяет только описанию, подписанному ключом, встроенным в эту сборку, и никогда не предлагает версию старее текущей";
    TipDiag => "Keys, tokens and passwords are removed from the report", "Ключи, токены и пароли удаляются из отчёта";
    TipPresence => "Takes effect at the next sign-in to the server; only contacts can look it up", "Действует со следующего входа на сервер; узнать могут только контакты";
    RelayNode => "Relay server", "Сервер-ретранслятор";
    RelayNodeDesc => "Used when no direct connection works; automatic picks the fastest healthy one per session", "Используется, если прямое соединение не работает; автоматически выбирается самый быстрый незагруженный для каждого сеанса";
    TipRelayNode => "Automatic: both PCs measure every relay; the lowest sum of both pings wins unless that relay is busy (a busy nearby relay loses to an idle farther one)", "Автоматически: оба ПК измеряют все ретрансляторы; побеждает минимальная сумма пингов, если ретранслятор не перегружен (загруженный близкий уступает свободному дальнему)";
    NodeDown => "not reachable", "недоступен";
    HostKnown => "known PC", "известный ПК";
    HostNeedsPw => "first connection needs password", "первое подключение — с паролем";
    HostKeyBad => "host key changed", "ключ ПК изменился";
    HostKeyChanged => "The identity key of {0} has changed since the last connection.\r\n\r\nThis happens after reinstalling ArchDesk on that PC, but it can also mean someone is impersonating it. The connection was stopped.\r\n\r\nForget the old key? The next connection will need the password.", "Ключ идентичности {0} изменился с прошлого подключения.\r\n\r\nТак бывает после переустановки ArchDesk на том ПК, но это может означать и подмену. Подключение остановлено.\r\n\r\nЗабыть старый ключ? Следующее подключение потребует пароль.";
    AskFiles => "{0} wants to transfer files to or from this PC.\r\n\r\nAllow for this session?", "{0} хочет передавать файлы на этот ПК или с него.\r\n\r\nРазрешить на этот сеанс?";
    // Session window
    OvAuth => "Checking the password…", "Проверка пароля…";
    OvConsent => "Waiting for the remote user to accept…", "Ожидание согласия удалённого пользователя…";
    OvWaitImage => "Waiting for the remote screen…", "Ожидание изображения удалённого экрана…";
    OvBlank => "The remote screen is black", "Удалённый экран чёрный";
    OvSecure => "The remote PC shows the lock screen or a permission prompt", "На удалённом ПК экран блокировки или запрос разрешения";
    OvNoCapture => "The remote PC cannot capture its screen", "Удалённый ПК не может передать свой экран";
    OvNoImage => "No image from the remote PC", "Нет изображения с удалённого ПК";
    OvCaptureBy => "(capture: {0})", "(захват: {0})";
    OvEndedTitle => "Session ended", "Сеанс завершён";
    OvCloseHint => "You can close this window.", "Окно можно закрыть.";
    ConsentWants => "wants to view and control this PC", "хочет видеть этот ПК и управлять им";
    ChipScreen => "Screen", "Экран";
    ConsentAlwaysShort => "Always allow this device", "Всегда разрешать это устройство";
    DenyBtn => "Decline", "Отклонить";
    ShotSaved => "Screenshot saved", "Скриншот сохранён";
    OpenFolder => "Open folder", "Открыть папку";
    ShotDir => "Screenshot folder", "Папка скриншотов";
    ShotDirDesc => "Empty: Pictures\\ArchDesk", "Пусто: Изображения\\ArchDesk";
    TipShotDir => "Where toolbar screenshots are saved.", "Куда сохраняются скриншоты из панели сеанса.";
    ChatToday => "Today", "Сегодня";
    ChatYesterday => "Yesterday", "Вчера";
    ChatSend => "Send (Enter)", "Отправить (Enter)";
    ChatPlaceholder => "Message…", "Сообщение…";
    TipChatInput => "Enter sends, Shift+Enter starts a new line.", "Enter — отправить, Shift+Enter — новая строка.";
    ChatEmpty => "No messages yet", "Сообщений пока нет";
    ChatNew => "{0} new ↓", "Новых: {0} ↓";
    ChatConnected => "Connected to {0}", "Подключено к {0}";
    ChatEnded => "Session ended: {0}", "Сеанс завершён: {0}";
    FmNotAllowed => "The host did not allow file transfer", "Хост не разрешил передачу файлов";
    FmNoUser => "No user is logged on to the remote PC: files are not available", "На удалённом ПК никто не вошёл в систему: файлы недоступны";
    FmAccessDenied => "Access denied", "Доступ запрещён";
    FmNotFound => "Folder not found", "Папка не найдена";
    FmEmpty => "This folder is empty", "Папка пуста";
    FmNoDrives => "No drives available", "Нет доступных дисков";
    UaFilesShort => "Files in unattended sessions", "Файлы в сеансах без присутствия";
    UaClipShort => "Clipboard in unattended sessions", "Буфер обмена в сеансах без присутствия";
    UaChatShort => "Chat in unattended sessions", "Чат в сеансах без присутствия";
    TipUaFiles => "Trusted devices may browse and transfer files as the logged-on user.", "Доверенные устройства работают с файлами от имени вошедшего пользователя.";
    TipUaClip => "Trusted devices may exchange clipboard text.", "Доверенные устройства могут обмениваться текстом буфера.";
    TipUaChat => "Trusted devices may chat with the logged-on user.", "Доверенные устройства могут писать в чат пользователю ПК.";
    ChatShow => "Show chat", "Показать чат";
    ChatHide => "Hide chat", "Скрыть чат";
    FilesHide => "Hide files", "Скрыть файлы";
    MonitorTip => "Monitor", "Монитор";
    KeysTip => "Keys and capture (PrtScr, Win+Shift+S stay on this PC)", "Клавиши и перехват (PrtScr, Win+Shift+S остаются на этом ПК)";
    SoundTip => "Sound", "Звук";
    MicTip => "Microphone", "Микрофон";
    ScreenshotTip => "Screenshot", "Скриншот";
    FullscreenTip => "Full screen (F11)", "Полный экран (F11)";
    PinTip => "Pin the toolbar", "Закрепить панель";
    ViewMode => "Scaling", "Масштаб";
    DotCursorLong => "Show the remote cursor as a dot", "Удалённый курсор точкой";
    Reconnecting => "reconnecting…", "переподключение…";
    Ended => "ended", "завершён";
    ViewFit => "Fit", "По окну";
    ViewFill => "Fill", "Заполнить";
    KeyCapture => "Capture keys", "Перехват клавиш";
    Yes => "Yes", "Да";
    SecGraphics => "Graphics & performance", "Графика и производительность";
    GfxProbing => "Checking the graphics hardware…", "Проверяем графическое оборудование…";
    GfxUi => "Interface rendering", "Отрисовка интерфейса";
    GfxUiDesc => "Software is the safe default on any GPU and in remote sessions", "Программная — безопасный вариант для любой видеокарты и удалённых сеансов";
    TipGfxUi => "Hardware draws the windows on the GPU (Direct2D); if it fails, ArchDesk switches back to software by itself", "Аппаратная рисует окна на видеокарте (Direct2D); при сбое ArchDesk сам вернётся к программной";
    GfxSoftware => "Software", "Программная";
    GfxHardware => "Hardware", "Аппаратная";
    GfxAdapter => "Graphics adapter", "Видеоадаптер";
    GfxAutoBest => "Automatic (best)", "Автоматически (лучший)";
    TipGfxAdapter => "Automatic ranks the GPUs: discrete before integrated, then more video memory, then the newer Direct3D level; if one fails the next is tried, then software. Laptops with two GPUs: with the software UI and a screen of 1080p or less, video is decoded on the integrated GPU (saves power, the discrete GPU stays idle)", "Автоматически видеокарты ранжируются: дискретная раньше встроенной, затем больше видеопамяти, затем новее уровень Direct3D; при сбое пробуется следующая, затем программный режим. Ноутбуки с двумя видеокартами: при программном интерфейсе и экране до 1080p видео декодирует встроенная (экономит энергию, дискретная простаивает)";
    GfxEffective => "Effective adapter: {0}", "Используемый адаптер: {0}";
    DepGfxHw => "Used only by the hardware options", "Используется только аппаратными режимами";
    GfxDecode => "Video decoding", "Декодирование видео";
    TipGfxDecode => "D3D11VA decodes H.264 on the GPU; software works everywhere", "D3D11VA декодирует H.264 на видеокарте; программное работает везде";
    GfxPresent => "Video presentation", "Вывод видео";
    GfxPresentDesc => "Software (WARP) is safe with odd drivers; takes effect with the next session", "Программный (WARP) надёжен при капризных драйверах; со следующего сеанса";
    TipGfxPresent => "Flip swap chain on the GPU = lowest latency", "Flip swap chain на видеокарте — минимальная задержка";
    GfxPresentSoftware => "Software (WARP)", "Программный (WARP)";
    GfxPresentFlip => "Hardware flip swap chain", "Аппаратный (flip swap chain)";
    GfxEncoder => "Host encoder", "Кодировщик на хосте";
    GfxOpenQuality => "Quality settings", "Настройки качества";
    TipGfxEncoder => "Hardware / software H.264 encoding is chosen on the Quality tab", "Аппаратное / программное кодирование H.264 — на вкладке «Качество»";
    GfxVulkan => "Vulkan renderer", "Отрисовка через Vulkan";
    GfxReport => "Capability report", "Отчёт о возможностях";
    GfxCopy => "Copy report", "Скопировать отчёт";
    TipGfxReport => "Adapters, feature levels, decode/encode support, Vulkan (also: ArchDesk.exe --gpu-report)", "Адаптеры, уровни возможностей, декодирование/кодирование, Vulkan (также ArchDesk.exe --gpu-report)";
    GfxResetTitle => "Reset graphics settings", "Сбросить настройки графики";
    GfxReset => "Reset", "Сбросить";
    TipGfxReset => "Back to software rendering and automatic choices", "Вернуть программную отрисовку и автоматический выбор";
    GfxWhyRdp => "not in a remote desktop session", "недоступно в сеансе удалённого рабочего стола";
    GfxWhyNoGpu => "no hardware Direct3D 10+ adapter", "нет аппаратного адаптера Direct3D 10+";
    GfxWhyDxva2 => "not supported by this build", "не поддерживается этой сборкой";
    GfxWhyNoVa => "no GPU with H.264 decode", "нет видеокарты с декодированием H.264";
    GfxResetAfterCrash => "Graphics settings were reset to the safe defaults (software rendering).", "Настройки графики сброшены на безопасные (программная отрисовка).";
    GfxFellBack => "Hardware graphics failed: software rendering is used", "Аппаратная графика не работает: используется программная отрисовка";
    BarBitrate => "BITRATE (MANUAL MODE)", "БИТРЕЙТ (РЕЖИМ «ВРУЧНУЮ»)";
    BarFps => "FRAME RATE", "ЧАСТОТА КАДРОВ";
    BarResolution => "RESOLUTION", "РАЗРЕШЕНИЕ";
    BarKeysSystem => "SYSTEM", "СИСТЕМА";
    BarKeysWindows => "WINDOWS", "WINDOWS";
    BarKeysCapture => "CAPTURE", "ПЕРЕХВАТ";
    BarVolume => "VOLUME", "ГРОМКОСТЬ";
    BarMic => "MICROPHONE", "МИКРОФОН";
    Favorites => "FAVORITES", "ИЗБРАННОЕ";
    AllPcs => "ALL PCS", "ВСЕ ПК";
    ConsentNoPassword => "…and connect without a password", "…и подключаться без пароля";
    TipNoPassword => "This device then connects with its key alone (proven during the encrypted handshake). Anyone using that PC gets in without a password: enable only for your own devices.", "Тогда это устройство подключается только по своему ключу (проверяется при зашифрованном рукопожатии). Любой, кто сидит за тем ПК, войдёт без пароля: включайте только для своих устройств.";
    TipConsentAlways => "Adds the device to the trusted list: no question next time (the password is still needed)", "Добавляет устройство в доверенные: в следующий раз без вопроса (пароль по-прежнему нужен)";
    TrustedNoPassword => "Without password", "Без пароля";
    OvHostAway => "The remote PC lost its network — waiting for it to come back ({0})", "Удалённый ПК потерял сеть — ждём его возвращения ({0})";
    OvLocalDown => "Your network is down — waiting for it ({0})", "Нет сети на этом ПК — ждём подключения ({0})";
    OvResumeHint => "The session resumes by itself (no password). To stop: Disconnect on the toolbar","Сеанс продолжится сам, без пароля. Отключиться: кнопка на панели";
    CrashTitle => "ArchDesk closed unexpectedly", "ArchDesk неожиданно закрылся";
    CrashText => "A crash report was saved. Sending it to the developer helps to fix the problem.", "Отчёт о сбое сохранён. Передайте его разработчику — это поможет исправить ошибку.";
    CrashOpen => "Open crash report folder", "Открыть папку с отчётом";
    ChatTyping => "typing…", "печатает…";
    ShotKey => "Screenshot hotkey", "Клавиша скриншота";
    ShotKeyDesc => "In the session window: F12, Ctrl+Shift+S, ... (empty = none); never sent to the remote PC", "В окне сеанса: F12, Ctrl+Shift+S, ... (пусто = нет); не передаётся на удалённый ПК";
    TipShotKey => "Saves a PNG of the remote screen to the screenshot folder", "Сохраняет PNG удалённого экрана в папку скриншотов";
    ShotClip => "Copy screenshots to the clipboard", "Копировать скриншоты в буфер обмена";
    TipShotClip => "Each screenshot is also put on this PC's clipboard", "Каждый скриншот также помещается в буфер обмена этого ПК";
    BadHotkey => "Unknown hotkey: {0} (use e.g. F12 or Ctrl+Shift+S)", "Неизвестная клавиша: {0} (например, F12 или Ctrl+Shift+S)";
    StatsTip => "RTT {0} ms (base {1} ms) · target {2} Mbit/s · encoder {3} Mbit/s · {4} fps", "RTT {0} мс (база {1} мс) · цель {2} Мбит/с · кодер {3} Мбит/с · {4} к/с";
    PlDesktop => "Desktop", "Рабочий стол";
    PlDownloads => "Downloads", "Загрузки";
    PlDocuments => "Documents", "Документы";
    PlPictures => "Pictures", "Изображения";
    PlVideos => "Videos", "Видео";
    PlMusic => "Music", "Музыка";
    PlHome => "Home folder", "Папка пользователя";
    PlTemp => "Temp", "Временные файлы";
    FmBack => "Back", "Назад";
    FmForward => "Forward", "Вперёд";
    FmDrivePick => "Choose a drive", "Выбрать диск";
    ChatPinTip => "Keep on top", "Поверх всех окон";
    ChatUnpinTip => "On top: click to release", "Поверх всех окон: нажмите, чтобы отключить";
    No => "No", "Нет";
    ShotKeysSend => "Send PrtScr and Win+Shift+S to the remote PC", "Отправлять PrtScr и Win+Shift+S на удалённый ПК";
    HideCapture => "Hide from screen capture", "Скрывать от захвата экрана";
    HideCaptureDesc => "The session window is black in screenshots and recordings on this PC", "Окно сеанса будет чёрным на скриншотах и записях экрана этого ПК";
    TipHideCapture => "Off: the Snipping Tool and recorders see the session window", "Выкл.: «Ножницы» и программы записи видят окно сеанса";
    Monitor => "Monitor {0}", "Монитор {0}";
    // Host tray
    TrayTip => "ArchDesk: {0} is controlling this PC", "ArchDesk: {0} управляет этим ПК";
    TrayStarted => "{0} is controlling this PC. Stop: tray icon menu", "{0} управляет этим ПК. Остановить — в меню значка";
    TrayAllowInput => "Allow mouse and keyboard", "Разрешить мышь и клавиатуру";
    TrayStop => "Stop session", "Завершить сеанс";
    TrayEnded => "Session with {0} ended: {1}", "Сеанс с {0} завершён: {1}";
    CurtainText => "ArchDesk: {0} is controlling this PC remotely. The screen stays dark until the session ends.", "ArchDesk: {0} удалённо управляет этим ПК. Экран остаётся тёмным до конца сеанса.";
    // Session toolbar
    Chat => "Chat", "Чат";
    FileManager => "Files", "Файлы";
    // Audio (M8)
    Mute => "Mute", "Без звука";
    MicDevice => "My microphone", "Мой микрофон";
    TraySendSound => "Send this PC's sound", "Передавать звук этого ПК";
    TrayAllowMic => "Play the controller's microphone", "Воспроизводить микрофон контроллера";
    TrayMicLocked => "Controller microphone: denied in Settings", "Микрофон контроллера: запрещён в настройках";
    TraySoundActive => "this PC's sound is being sent", "передаётся звук этого ПК";
    TrayMicActive => "the controller's microphone is on", "микрофон контроллера включён";
    TrayNoFavorites => "No favorites yet", "Избранного пока нет";
    CallDeclined => "{0} declined the invitation", "{0} отклонил(а) приглашение";
    CallTitle => "ArchDesk call", "Звонок ArchDesk";
    CamBlocked => "Camera access is off in Windows privacy settings (Settings > Privacy > Camera)", "Доступ к камере выключен в настройках конфиденциальности Windows (Параметры > Конфиденциальность > Камера)";
    CamNoDevice => "Windows reports no camera. Check the camera switch / Fn key, privacy shutter, USB cable, or Device Manager", "Windows не видит камеру. Проверьте переключатель камеры / клавишу Fn, шторку, USB-кабель или Диспетчер устройств";
    CamReady => "Ready: {0}", "Готова: {0}";
    CamNotUsable => "Only cameras that calls cannot use (DirectShow-only): {0}", "Есть только камеры, недоступные для звонков (только DirectShow): {0}";
    CamPolicy => "Camera access is blocked by an administrator policy", "Доступ к камере запрещён политикой администратора";
    CamDeviceOff => "Camera access for this device is off in Windows privacy settings", "Доступ к камере для этого устройства выключен в настройках конфиденциальности Windows";
    CamBusy => "The camera {0} is in use by another app or could not start", "Камера {0} занята другим приложением или не запустилась";
    CamOpenPrivacy => "Open camera privacy settings", "Открыть настройки конфиденциальности камеры";
    CamRefresh => "Refresh", "Обновить";
    DefaultMark => "{0} (default)", "{0} (по умолчанию)";
    TipCamStatus => "What Windows reports about the camera; refresh after plugging one in", "Что Windows сообщает о камере; обновите после подключения";
    CamStatusRow => "Camera status", "Состояние камеры";
    CamKindBuiltIn => "built-in", "встроенная";
    CamKindExternal => "USB", "USB";
    CamKindVirtual => "virtual", "виртуальная";
    ShareScreenN => "Screen {0}", "Экран {0}";
    ShareTitle => "Share in the call", "Показать в звонке";
    InviteTitle => "Invite to the call", "Пригласить в звонок";
    IncomingTitle => "Incoming call", "Входящий звонок";
    CallRing => "Ring for incoming calls", "Звонок при входящем вызове";
    CallDnd => "Do not disturb", "Не беспокоить";
    CallDndDesc => "Invitations are not shown, only listed as missed", "Приглашения не показываются, только попадают в пропущенные";
    CallJoinMuted => "Join calls with the microphone off", "Входить в звонки с выключенным микрофоном";
    TipCallRing => "Play the Windows incoming-call sound while an invitation shows", "Проигрывать звук входящего вызова Windows, пока показано приглашение";
    TipCallDnd => "Silence call invitations", "Не показывать приглашения в звонки";
    TipCallJoinMuted => "Your microphone starts muted when you join", "Микрофон выключен при входе в звонок";
    IncomingCalling => "is calling you \u{00b7} {0} in the call", "звонит вам \u{00b7} участников: {0}";
    IncomingJoin => "Join", "Присоединиться";
    IncomingJoinCam => "Join", "Присоединиться";
    IncomingJoinNoCam => "Join with camera off", "Без камеры";
    IncomingDecline => "Decline", "Отклонить";
    IncomingInCall => "In the call: {0}", "В звонке: {0}";
    IncomingMute => "Mute my microphone", "Выключить мой микрофон";
    CallMissedRow => "Missed call", "Пропущенный звонок";
    TipIncomingOpen => "Open the full call card", "Открыть карточку звонка";
    TipIncomingJoin => "Join with the camera off", "Присоединиться без камеры";
    TipIncomingJoinCam => "Join with the camera on", "Присоединиться с камерой";
    TipIncomingDecline => "Decline the invitation", "Отклонить приглашение";
    TipIncomingMute => "Join with the microphone off", "Войти с выключенным микрофоном";
    InviteSearch => "Search contacts", "Поиск контактов";
    InviteAllOnline => "Select all online", "Выбрать всех в сети";
    InviteN => "Invite {0}", "Пригласить: {0}";
    InviteInvited => "invited", "приглашён";
    InviteRinging => "ringing", "звонит";
    InviteDeclined => "declined", "отклонил";
    InviteOffline => "offline", "не в сети";
    InviteMissed => "no answer", "нет ответа";
    NotifierStop => "Stop call notifications", "Остановить уведомления о звонках";
    NotifierTip => "ArchDesk: call notifications are on", "ArchDesk: уведомления о звонках включены";
    CallNotifier => "Keep the notifier running", "Держать уведомления запущенными";
    CallNotifierDesc => "With the service installed, a small tray agent rings for invitations while the window is closed", "При установленной службе небольшой агент в трее сообщает о приглашениях, когда окно закрыто";
    CallsOnlyRunning => "Invitations arrive only while ArchDesk is running; enable Start with Windows + tray mode", "Приглашения приходят, только пока ArchDesk запущен; включите автозапуск с Windows и режим трея";
    TipCallNotifier => "Used when the unattended service is installed: the notifier starts at logon (memory < 20 MB)", "Работает при установленной службе: агент уведомлений запускается при входе (память < 20 МБ)";
    StrongVerify => "Strong file check (BLAKE3)", "Строгая проверка файлов (BLAKE3)";
    StrongVerifyDesc => "Sent files also carry a BLAKE3 hash; received ones are checked when it is present", "Отправляемые файлы получают хеш BLAKE3; полученные проверяются, если он есть";
    TipStrongVerify => "CRC-32 always checks; the channel is already authenticated end to end", "CRC-32 проверяется всегда; канал и так защищён сквозной аутентификацией";
    CallStageContacting => "Contacting the server…", "Связь с сервером…";
    CallStageBinding => "Connecting to the media node…", "Подключение к медиаузлу…";
    CallStageKeys => "Exchanging keys…", "Обмен ключами…";
    CallFailNoAnswer => "The server did not answer (15 s). Check the connection and retry.", "Сервер не ответил (15 с). Проверьте связь и повторите.";
    CallFailNoNode => "The server has no media node for calls right now.", "У сервера сейчас нет медиаузла для звонков.";
    CallFailNodeUnreachable => "The media node does not answer (UDP blocked, node down, or it silently refused the ticket).", "Медиаузел не отвечает (UDP закрыт, узел недоступен или молча отклонил билет).";
    CallFailNodeRefused => "The media node refused this call (another version or key).", "Медиаузел отклонил звонок (другая версия или ключ).";
    CallRetry => "Retry", "Повторить";
    CallJoinFailedN => "Could not join the call: {0}", "Не удалось войти в звонок: {0}";
    CallJoinNotOnline => "the window could not reach the server", "окно не смогло подключиться к серверу";
    CallJoinNoAnswer => "the call did not answer", "звонок не ответил";
    AnswerNoServer => "Cannot reach the server: no server address is configured.", "Нет связи с сервером: не задан адрес сервера.";
    AnswerOfflineN => "Cannot reach the server: {0}", "Нет связи с сервером: {0}";
    OpenSettings => "Open settings", "Открыть настройки";
    CallStateMicOff => "mic off", "микрофон выкл.";
    CallStateMicOffHost => "mic off (host)", "микрофон выкл. хозяином";
    CallStateCamera => "camera", "камера";
    CallStateScreen => "screen", "экран";
    CallPeopleN => "Participants ({0})", "Участники ({0})";
    CallDeafen => "Deafen", "Не слышать";
    CallUndeafen => "Hear again", "Снова слышать";
    TipCallDeafen => "Hear nobody (only for me) · Ctrl+D", "Никого не слышать (только для меня) · Ctrl+D";
    CallMuteOthersForMe => "Mute others for me", "Заглушить всех для меня";
    TipCallMuteOthersForMe => "Mute everyone else, only on this PC (remembered per person)", "Заглушить всех остальных только на этом ПК (запоминается для каждого)";
    CallMuteAll => "Mute all", "Выключить всем микрофон";
    TipCallMuteAll => "Host: mute everyone else (they can unmute)", "Хозяин: выключить микрофон всем остальным (они могут включить)";
    CallLock => "Lock call", "Закрыть вход";
    CallUnlock => "Unlock call", "Открыть вход";
    TipCallLock => "Host: nobody new can join (present people can rejoin)", "Хозяин: новые участники не смогут войти (присутствующие могут переподключиться)";
    CallHost => "host", "хозяин";
    TipCallPersonMore => "Volume, mute for me, video for me and (host) moderation", "Громкость, заглушить для меня, видео для меня и (хозяин) модерация";
    TipCallMuteForMe => "Mute this person only for me", "Заглушить этого человека только для меня";
    TipCallVolume => "This person's volume for me (0-200 %, remembered)", "Громкость этого человека для меня (0-200 %, запоминается)";
    TipCallPeople => "Participants: volumes, mute for me, host controls", "Участники: громкость, заглушить для меня, управление хозяина";
    CallMuteForMe => "Mute for me", "Заглушить для меня";
    CallMutedForMe => "muted for me", "заглушен для меня";
    CallVideoOffForMe => "Turn video off for me", "Отключить видео для меня";
    CallResetPerson => "Reset my settings for this person", "Сбросить мои настройки для этого человека";
    CallHostMute => "Mute (can unmute)", "Выключить микрофон (может включить)";
    CallHostHardMute => "Mute (until I allow)", "Выключить микрофон (пока не разрешу)";
    CallHostAllowUnmute => "Allow to unmute", "Разрешить включить микрофон";
    CallHostCameraOff => "Turn camera off", "Выключить камеру";
    CallHostStopShare => "Stop screen share", "Остановить показ экрана";
    CallHostMakeHost => "Make host", "Сделать хозяином";
    CallHostBan => "Ban from this call", "Запретить вход в этот звонок";
    CallBanAsk => "Remove this person and do not let them back into this call?", "Убрать этого человека и не пускать обратно в этот звонок?";
    CallHardMuted => "Muted by the host: you can unmute when the host allows it", "Хозяин звонка выключил вам микрофон: включить можно, когда он разрешит";
    CallMutedByHost => "Muted by the host (you can unmute)", "Хозяин звонка выключил вам микрофон (можно включить)";
    CallUnmuteAllowed => "The host allows you to unmute", "Хозяин разрешил включить микрофон";
    CallCameraOffByHost => "The host turned your camera off", "Хозяин выключил вашу камеру";
    CallShareStoppedByHost => "The host stopped your screen share", "Хозяин остановил ваш показ экрана";
    CallYouAreHost => "You are the host now", "Теперь вы хозяин звонка";
    HideCallWindows => "Hide call windows from screen capture", "Скрывать окна звонков от захвата экрана";
    HideCallWindowsDesc => "Screenshots and recorders on this PC do not see the call windows", "Скриншоты и запись экрана на этом ПК не видят окна звонков";
    TipHideCallWindows => "Off: call windows appear in screenshots; a whole-screen share hides the call window only while it lasts", "Выкл.: окна звонков видны на скриншотах; при показе всего экрана окно звонка скрыто только на это время";
    IncomingWhileInCall => "you are in a call: Join switches", "вы в звонке: «Войти» переключит";
    CallRetryingN => "Retrying in {0} s ({1}/3).", "Повтор через {0} с ({1}/3).";
    CallCancel => "Cancel", "Отмена";
    TipCallRetry => "Try to connect the call again", "Попробовать подключить звонок снова";
    InviteNoApp => "app not running on that PC", "на том ПК не запущено приложение";
    TipInviteOnline => "Online now (click to select, Shift+click for a range)", "Сейчас в сети (щелчок выбирает, Shift+щелчок диапазон)";
    TipInviteOffline => "Not shown as online (they get the invitation only if they are online)", "Не в сети (приглашение придёт, только если контакт в сети)";
    TipInviteSearch => "Filter by name or ID", "Фильтр по имени или ID";
    TipInviteAllOnline => "Select every contact that is online", "Выбрать всех контактов в сети";
    ShareScreens => "Screens", "Экраны";
    ShareWindows => "Windows", "Окна";
    ShareSearch => "Search windows", "Поиск окон";
    ShareNoWgc => "Window sharing needs Windows 10 version 1903 or later; share a whole screen instead", "Показ окна требует Windows 10 версии 1903 или новее; покажите весь экран";
    ShareGo => "Share", "Показать";
    ShareCursor => "Show the mouse pointer", "Показывать указатель мыши";
    ShareNothing => "Nothing to share here", "Здесь нечего показать";
    SharingN => "Sharing: {0}", "Показ: {0}";
    ShareStop => "Stop", "Остановить";
    TipShareRefresh => "Refresh the list and thumbnails", "Обновить список и миниатюры";
    TipShareCursor => "Include the mouse pointer in the shared window", "Показывать указатель мыши в окне";
    TipShareSearch => "Filter by window title or app name", "Фильтр по заголовку окна или имени приложения";
    TipSharePreview => "What others see. Click: move to another corner; double click: hide", "Что видят участники. Щелчок: другой угол; двойной щелчок: скрыть";
    ShareMinimized => "The shared window is minimized: others see its last picture", "Показываемое окно свёрнуто: участники видят последний кадр";
    ShareBlack => "The shared window shows protected content (black for others)", "Показываемое окно содержит защищённое содержимое (у участников чёрный экран)";
    ShareClosed => "The shared window was closed: sharing stopped", "Показываемое окно закрыто: показ остановлен";
    ScreenNoEncoder => "Screen sharing needs an H.264 encoder", "Для показа экрана нужен кодировщик H.264";
    CallScreenOf => "{0} \u{00b7} screen", "{0} \u{00b7} экран";
    CallMicAsk => "Use the microphone \u{201c}{0}\u{201d} for calls? Others in the call hear it while it is on.", "Использовать микрофон \u{00ab}{0}\u{00bb} для звонков? Пока он включён, его слышат участники звонка.";
    CallCamAsk => "Use the camera \u{201c}{0}\u{201d} for calls? Others in the call see it while it is on.", "Использовать камеру \u{00ab}{0}\u{00bb} для звонков? Пока она включена, её видят участники звонка.";
    CameraRow => "Camera", "Камера";
    FirstCamera => "First camera", "Первая камера";
    CameraPreview => "Camera preview", "Предпросмотр камеры";
    CameraPreviewDesc => "Only while shown here (the camera light is on)", "Только пока показан здесь (горит индикатор камеры)";
    PreviewShow => "Show", "Показать";
    PreviewHide => "Hide", "Скрыть";
    TipCamera => "Camera used in calls", "Камера для звонков";
    TipCameraPreview => "Check the picture of the selected camera", "Проверить изображение выбранной камеры";
    CallYou => "You", "Вы";
    CallKeyChanged => "Device key changed: no audio exchanged", "Ключ устройства изменился: звук не передаётся";
    CallStatsLine => "loss {0} % \u{00b7} {1} kbit/s \u{00b7} buffer {2} ms", "потери {0} % \u{00b7} {1} кбит/с \u{00b7} буфер {2} мс";
    CallConnecting => "Connecting the call…", "Подключение звонка…";
    CallCodeN => "Code {0}", "Код {0}";
    CallNoContacts => "No contacts in the address book", "В адресной книге нет контактов";
    CallVolumeN => "Volume {0} %", "Громкость {0} %";
    CallSpotlight => "Spotlight", "Крупно";
    CallRemove => "Remove from the call", "Удалить из звонка";
    CallRemoveAsk => "Remove this participant from the call?", "Удалить этого участника из звонка?";
    NavRemote => "Remote desktop", "Удалённый рабочий стол";
    NavCalls => "Calls", "Звонки";
    NavInCall => "In call", "В звонке";
    CallContacts => "Call contacts", "Позвонить контактам";
    TipCallContactsAdd => "Invite contacts from the address book into this call", "Пригласить контакты из адресной книги в этот звонок";
    TipCallContactsNone => "The address book is empty: add a PC under Remote desktop first", "Адресная книга пуста: сначала добавьте ПК в разделе «Удалённый рабочий стол»";
    TipCallContactsOffline => "Not connected to the server", "Нет подключения к серверу";
    TipCallContacts => "Pick contacts from the address book and call them", "Выбрать контакты из адресной книги и позвонить им";
    TipNavRemote => "Remote desktop: connect, address book, recent (Ctrl+Shift+1)", "Удалённый рабочий стол: подключение, адресная книга, недавние (Ctrl+Shift+1)";
    TipNavCalls => "Calls: start, join, history, devices (Ctrl+Shift+2)", "Звонки: начать, присоединиться, история, устройства (Ctrl+Shift+2)";
    TipNavStart => "Start a new call (Ctrl+Shift+N)", "Начать новый звонок (Ctrl+Shift+N)";
    TipNavInCall => "Return to the call window", "Вернуться в окно звонка";
    CallStart => "Start a call", "Начать звонок";
    CallStartHint => "Up to 4 people, end-to-end encrypted. Share the code or invite contacts.", "До 4 человек, сквозное шифрование. Поделитесь кодом или пригласите контакты.";
    CallJoinLabel => "Join with a code", "Присоединиться по коду";
    CallJoin => "Join", "Войти";
    CallBadCode => "Six digits, e.g. 482 913", "Шесть цифр, например 482 913";
    CallInCall => "In a call \u{00b7} code {0} \u{00b7} {1} people", "Идёт звонок \u{00b7} код {0} \u{00b7} участников: {1}";
    CallOpen => "Open call", "Открыть звонок";
    CallLeave => "Leave", "Выйти";
    CallDevices => "Devices…", "Устройства…";
    CallHistory => "RECENT CALLS", "НЕДАВНИЕ ЗВОНКИ";
    CallHistoryEmpty => "No calls yet", "Звонков пока не было";
    CallEndedN => "Call ended: {0}", "Звонок завершён: {0}";
    TipCallTile => "Right click: volume, spotlight, remove", "Правый клик: громкость, крупно, удалить";
    TipCallCopyCode => "Copy the join code", "Скопировать код для входа";
    TipCallMute => "Mute the microphone (Ctrl+M)", "Выключить микрофон (Ctrl+M)";
    TipCallUnmute => "Unmute the microphone (Ctrl+M)", "Включить микрофон (Ctrl+M)";
    TipCallCamera => "Camera (Ctrl+E): coming with video calls", "Камера (Ctrl+E): появится с видеозвонками";
    TipCallScreen => "Share screen: coming with video calls", "Показ экрана: появится с видеозвонками";
    TipCallInvite => "Invite a contact from the address book", "Пригласить контакт из адресной книги";
    TipCallLayout => "Grid or spotlight", "Сетка или крупный план";
    TipCallStats => "Show loss, bitrate and buffer per participant", "Показать потери, битрейт и буфер участников";
    TipCallFull => "Fullscreen", "Во весь экран";
    TipCallLeave => "Leave the call", "Выйти из звонка";
    TipCallStart => "Start a new call and get a join code", "Начать новый звонок и получить код";
    TipCallJoin => "Join the call with this code", "Войти в звонок по этому коду";
    TipCallCode => "The 6-digit code someone shared with you", "6-значный код, которым с вами поделились";
    TipCallOpen => "Show the call window", "Показать окно звонка";
    TipCallLeaveMain => "Leave the running call", "Выйти из текущего звонка";
    TipCallDevices => "Microphone, speakers and level meter (Settings > Audio)", "Микрофон, динамики и индикатор уровня (Настройки > Звук)";
    CallNodeFull => "The media server is busy, trying another one", "Медиасервер занят, пробуем другой";
    TrayOpenMain => "Open ArchDesk", "Открыть ArchDesk";
    TraySettings => "Settings…", "Настройки…";
    TrayQuit => "Quit ArchDesk", "Выйти из ArchDesk";
    TrayMainTip => "ArchDesk: online, click to open", "ArchDesk: в сети, нажмите, чтобы открыть";
    TrayStillRunning => "ArchDesk keeps running here: click the icon to open it, right click for favorites and quit", "ArchDesk продолжает работать здесь: нажмите на значок, чтобы открыть; правый клик — избранное и выход";
    InstanceStuck => "ArchDesk is already running on this PC but does not respond.\r\n\r\nWait a moment and try again, or end the running copy and open a new one.", "ArchDesk уже запущен на этом ПК, но не отвечает.\r\n\r\nПодождите немного и повторите, или завершите запущенную копию и откройте новую.";
    InstanceRetry => "Try again", "Повторить";
    InstanceEnd => "End it and open", "Завершить и открыть";
    TipTray => "Close and minimise hide the window to the notification area; ArchDesk stays online for connections", "Закрытие и сворачивание прячут окно в область уведомлений; ArchDesk остаётся в сети";
    ViewOnly => "View only", "Только просмотр";
    Disconnect => "Disconnect", "Отключить";
    // Calls: echo cancellation, devices, share sound (2026-11-28)
    CallAecUnavailable => "Echo cancellation is unavailable — use headphones", "Эхоподавление недоступно — используйте наушники";
    CallDevicesMic => "Microphone", "Микрофон";
    CallDevicesSpeakers => "Speakers", "Динамики";
    CallDevicesDefault => "System default", "Системное по умолчанию";
    CallDevicesNone => "No devices found", "Устройства не найдены";
    TipCallAudioDevices => "Microphone and speakers for this call", "Микрофон и динамики для этого звонка";
    ShareSound => "Share computer sound", "Захватывать звук с ПК";
    TipShareSound => "Send what this PC plays (a window: that app's sound; a screen: all sound except ArchDesk)", "Передавать звук ПК (окно — звук этого приложения, экран — весь звук, кроме ArchDesk)";
    SvcStatusStarting => "Service: starting…", "Служба: запускается…";
    SvcRowNotInstalled => "Not installed", "Не установлена";
    SvcRowRunning => "Running", "Запущена";
    SvcRowRunningOff => "Running, unattended sessions are off in its settings", "Запущена, сеансы без присутствия выключены в её настройках";
    SvcRowStopped => "Stopped", "Остановлена";
    SvcRowStarting => "Starting…", "Запускается…";
    SvcRowStopping => "Stopping…", "Останавливается…";
    RemoveBtn => "Remove", "Удалить";
    DepSvcInstalled => "The service is not installed.", "Служба не установлена.";
    TipUaService => "On: installs or starts the service (one UAC prompt). Off: stops it, it stays installed.", "Вкл.: устанавливает или запускает службу (один запрос UAC). Выкл.: останавливает её, служба остаётся установленной.";
    UaStopAsk => "Turn off unattended access?\r\n\r\nThe service stops and no longer starts with Windows; it stays installed with its settings. Until you turn it on again, someone must be at this PC to accept a connection.", "Выключить постоянный доступ?\r\n\r\nСлужба остановится и перестанет запускаться вместе с Windows; она останется установленной со своими настройками. Пока доступ не включён снова, подключение должен принять человек у этого ПК.";
}

/// "5 min ago" style text for a past timestamp.
pub fn ago(then_ms: Option<u64>, now_ms: u64) -> String {
    let Some(t) = then_ms else {
        return tr(S::Never).into();
    };
    let min = now_ms.saturating_sub(t) / 60_000;
    match min {
        0 => tr(S::JustNow).into(),
        1..60 => trf(S::AgoMin, &[&min.to_string()]),
        60..1440 => trf(S::AgoHour, &[&(min / 60).to_string()]),
        _ => trf(S::AgoDay, &[&(min / 1440).to_string()]),
    }
}

/// One-time password: 8 characters from an alphabet without look-alikes
/// (no 0/O, 1/l/I), ARCHITECTURE §5.3.
pub fn temp_password() -> String {
    const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut b = [0u8; 8];
    // L6: never a predictable password when the OS RNG fails (abort instead).
    getrandom::fill(&mut b).expect("OS random number generator unavailable");
    // 256 % 32 == 0: no modulo bias.
    b.iter()
        .map(|x| ALPHABET[usize::from(*x) % ALPHABET.len()] as char)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// L6: one-time passwords are random (8 chars from 32 = 40 bits), never a fixed fallback.
    #[test]
    fn temp_passwords_are_random() {
        let v: std::collections::HashSet<String> = (0..200).map(|_| temp_password()).collect();
        assert_eq!(v.len(), 200);
        assert!(v.iter().all(|p| p.len() == 8 && p != "aaaaaaaa"));
    }

    #[test]
    fn every_string_has_both_languages() {
        for s in S::ALL {
            assert!(!s.text(Lang::En).is_empty(), "{s:?}");
            assert!(!s.text(Lang::Ru).is_empty(), "{s:?}");
        }
        // Placeholders match between languages.
        for s in S::ALL {
            for i in 0..4 {
                let p = format!("{{{i}}}");
                assert_eq!(
                    s.text(Lang::En).contains(&p),
                    s.text(Lang::Ru).contains(&p),
                    "{s:?} {p}"
                );
            }
        }
    }

    #[test]
    fn language_resolution_and_format() {
        assert_eq!(resolve("auto", true), Lang::Ru);
        assert_eq!(resolve("auto", false), Lang::En);
        assert_eq!(resolve("EN", true), Lang::En);
        assert_eq!(resolve("ru", false), Lang::Ru);
        assert_eq!(
            S::Connecting.text(Lang::En).replace("{0}", "x"),
            "Connecting to x…"
        );
    }

    #[test]
    fn end_reasons_are_translated_or_shown_as_they_are() {
        assert_eq!(
            reason_ru("closed by the remote side"),
            "его закрыли на том ПК"
        );
        assert_eq!(reason_ru("closed"), "закрыт");
        assert_eq!(
            reason_ru("screen capture failed: x"),
            "не удалось захватить экран: x"
        );
        assert_eq!(reason_ru("something new"), "something new");
    }

    #[test]
    fn password_alphabet() {
        let p = temp_password();
        assert_eq!(p.len(), 8);
        assert!(
            p.chars()
                .all(|c| c.is_ascii_alphanumeric() && !"0O1lI".contains(c))
        );
    }
}
