//! What can be cleaned: items of a few targets each, below known places.
//!
//! Every target is a folder below a [`Base`] — never a mask over a whole disk.
//! The owner's machine (2026-10-28) showed why: another cleaner, removing
//! `*.prv`, `*.bak` and `*log.txt` wherever they were, took the Acronis
//! agent's keys (`rsa.prv`), a document's backup (`Работа.odt.bak`) and
//! DaVinci Resolve's settings with the junk.
//!
//! Temporary folders are cleaned of files a day old and more: that same
//! cleaner deleted files a running program had written minutes before.

use own_backup_common::lang::Localized;
use own_backup_common::{tr, tr_both};
use serde::Serialize;

/// Where a target's folder is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    /// The Windows folder (`%SystemRoot%`).
    Windows,
    /// `%ProgramData%`.
    ProgramData,
    /// A user's local application data (`<profile>\AppData\Local`).
    LocalAppData,
    /// A user's roaming application data (`<profile>\AppData\Roaming`).
    RoamingAppData,
    /// What low-rights programs keep (`<profile>\AppData\LocalLow`).
    LocalLowAppData,
    /// A user's recycle bin on every volume (`X:\$Recycle.Bin\<SID>`).
    RecycleBin,
    /// A user's profile folder (`C:\Users\<name>`).
    Profile,
    /// The root of the drive Windows is on (`C:\`).
    SystemDrive,
    /// Files matching the junk masks below the users' profiles and the folders
    /// added ([`crate::junk`]); the target's own path and masks are unused.
    Junk,
    /// One of Windows' own cleanup handlers, named by the target's path
    /// ([`crate::volume_cache`]), on the system volume.
    VolumeCache,
    /// The component store, DISM's to measure and clean
    /// ([`crate::component_store`]).
    ComponentStore,
    /// Linux: a user's home folder (`/home/anna`).
    Home,
    /// Linux: the system's root (`/`) — root's to clean.
    Root,
    /// Linux: a system command's work, named by the target's path
    /// ([`crate::linux_system`]: the journal, old snap revisions, apt).
    Command,
}

impl Base {
    /// One folder per chosen user, not one for the system.
    pub fn per_user(self) -> bool {
        matches!(
            self,
            Base::LocalAppData
                | Base::RoamingAppData
                | Base::LocalLowAppData
                | Base::RecycleBin
                | Base::Profile
                | Base::Junk
                | Base::Home
        )
    }
}

/// A key of each chosen user's registry ([`crate::registry`]) whose values —
/// and, if asked, subkeys — go. The key itself stays.
#[derive(Debug, Clone, Copy)]
pub struct RegTarget {
    /// Below the user's hive (`Software\Microsoft\…\Explorer\RunMRU`). A part
    /// with `*` or `?` stands for every subkey its name matches
    /// (`Office\*\Word\File MRU`: every Office version).
    pub path: &'static str,
    /// Value names that go (`*` and `?`); empty — every value but the
    /// default one, which is never touched.
    pub values: &'static [&'static str],
    /// Its subkeys go as well, whole.
    pub subkeys: bool,
    /// Programs that keep the list in memory and write it back when they
    /// close: while one runs, the key is left.
    pub programs: &'static [&'static str],
}

const fn reg(path: &'static str, subkeys: bool) -> RegTarget {
    RegTarget {
        path,
        values: &[],
        subkeys,
        programs: &[],
    }
}

/// A key of a program's: left while the program runs.
const fn reg_of(
    path: &'static str,
    values: &'static [&'static str],
    subkeys: bool,
    programs: &'static [&'static str],
) -> RegTarget {
    RegTarget {
        path,
        values,
        subkeys,
        programs,
    }
}

/// A target of a program's: left while the program runs.
const fn of_program(t: Target, programs: &'static [&'static str]) -> Target {
    Target { programs, ..t }
}

/// A folder and which of its files go.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub base: Base,
    /// Below the base, `\`-separated; empty for the base itself. A part with
    /// `*` or `?` stands for every folder its name matches (a browser's
    /// profiles: `User Data\*\Cache`).
    pub path: &'static str,
    /// File names that go (`*` and `?`, case-insensitive); empty — every file.
    pub masks: &'static [&'static str],
    /// The whole tree, or only the files directly in the folder.
    pub recursive: bool,
    /// Only what has not been written for this many hours.
    pub min_age_hours: u32,
    /// Names never removed, wherever they are (the recycle bin's
    /// `desktop.ini`).
    pub keep: &'static [&'static str],
    /// Programs (`chrome.exe`) whose files these are: while one runs, the
    /// folder is left — its databases are open and in use.
    pub programs: &'static [&'static str],
    /// The file is edited rather than removed when the run asks to keep its
    /// last days ([`crate::engine::Options`]).
    pub trim: Option<Trim>,
}

/// How a database is cut down instead of removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trim {
    /// A Chromium browser's `History` ([`crate::history`]).
    ChromiumHistory,
}

pub(crate) const fn tree(base: Base, path: &'static str, min_age_hours: u32) -> Target {
    Target {
        base,
        path,
        masks: &[],
        recursive: true,
        min_age_hours,
        keep: &[],
        programs: &[],
        trim: None,
    }
}

pub(crate) const fn files(
    base: Base,
    path: &'static str,
    masks: &'static [&'static str],
    min_age_hours: u32,
) -> Target {
    Target {
        base,
        path,
        masks,
        recursive: false,
        min_age_hours,
        keep: &[],
        programs: &[],
        trim: None,
    }
}

/// Windows' cleanup handler `name` (`VolumeCaches\<name>`).
const fn handler(name: &'static str) -> Target {
    Target {
        base: Base::VolumeCache,
        path: name,
        masks: &[],
        recursive: false,
        min_age_hours: 0,
        keep: &[],
        programs: &[],
        trim: None,
    }
}

/// A day: what a running program or installer still uses is younger.
pub(crate) const DAY: u32 = 24;
/// A week: logs that may still explain a recent failure are younger.
pub(crate) const WEEK: u32 = 7 * 24;

/// One line of the window's list.
#[derive(Debug, Clone, Copy)]
pub struct Item {
    pub id: &'static str,
    pub group: &'static str,
    /// Ticked when nothing was chosen before.
    pub default_on: bool,
    pub targets: &'static [Target],
    /// Registry keys of each chosen user.
    pub keys: &'static [RegTarget],
}

impl Item {
    /// Cleaned in each chosen user's folders or registry (as well).
    pub fn per_user(&self) -> bool {
        !self.keys.is_empty() || self.targets.iter().any(|t| t.base.per_user())
    }

    /// Windows' own components (a previous installation, superseded
    /// updates): removed from an administrator's window only.
    pub fn admin_only(&self) -> bool {
        self.targets.iter().any(|t| {
            matches!(
                t.base,
                Base::VolumeCache | Base::ComponentStore | Base::Root | Base::Command
            )
        })
    }

    /// Cleaned only when asked for in the window, never on a schedule or
    /// before a copy: the junk masks find files no folder of ours vouches for.
    pub fn manual_only(&self) -> bool {
        self.targets.iter().any(|t| t.base == Base::Junk)
    }
}

/// Groups, in the order the window shows them.
pub const GROUPS: &[&str] = &[
    "temp", "system", "reports", "caches", "windows", "browsers", "programs", "traces", "junk",
];

// Programs whose lists and caches the "programs" items clean.
const OFFICE: &[&str] = &[
    "winword.exe",
    "excel.exe",
    "powerpnt.exe",
    "msaccess.exe",
    "mspub.exe",
    "visio.exe",
    "onenote.exe",
];
const PAINT: &[&str] = &["mspaint.exe"];
const WORDPAD: &[&str] = &["wordpad.exe"];
const MEDIA_PLAYER: &[&str] = &["wmplayer.exe"];
const MPC_HC: &[&str] = &["mpc-hc64.exe", "mpc-hc.exe"];
const SEVEN_ZIP: &[&str] = &["7zfm.exe", "7zg.exe"];
const WINRAR: &[&str] = &["winrar.exe"];
const ACROBAT: &[&str] = &["acrord32.exe", "acrobat.exe"];
const REGEDIT: &[&str] = &["regedit.exe"];
const TELEGRAM: &[&str] = &["telegram.exe"];
const DISCORD: &[&str] = &["discord.exe"];
const VS_CODE: &[&str] = &["code.exe"];
const STEAM: &[&str] = &["steam.exe", "steamwebhelper.exe"];
const XNVIEW: &[&str] = &["xnviewmp.exe"];
const QBITTORRENT: &[&str] = &["qbittorrent.exe"];
const ZED: &[&str] = &["zed.exe"];
const RESOLVE: &[&str] = &["resolve.exe"];
const OBS: &[&str] = &["obs64.exe"];

/// What the window calls a program it asks to close.
const PROGRAM_NAMES: &[(&str, &str)] = &[
    ("winword.exe", "Microsoft Word"),
    ("excel.exe", "Microsoft Excel"),
    ("powerpnt.exe", "Microsoft PowerPoint"),
    ("msaccess.exe", "Microsoft Access"),
    ("mspub.exe", "Microsoft Publisher"),
    ("visio.exe", "Microsoft Visio"),
    ("onenote.exe", "Microsoft OneNote"),
    ("mspaint.exe", "Paint"),
    ("wordpad.exe", "WordPad"),
    ("wmplayer.exe", "Windows Media Player"),
    ("mpc-hc64.exe", "MPC-HC"),
    ("mpc-hc.exe", "MPC-HC"),
    ("7zfm.exe", "7-Zip"),
    ("7zg.exe", "7-Zip"),
    ("winrar.exe", "WinRAR"),
    ("acrord32.exe", "Adobe Acrobat Reader"),
    ("acrobat.exe", "Adobe Acrobat"),
    ("regedit.exe", "regedit"),
    ("mstsc.exe", "mstsc"),
    ("telegram.exe", "Telegram"),
    ("discord.exe", "Discord"),
    ("code.exe", "Visual Studio Code"),
    ("steam.exe", "Steam"),
    ("steamwebhelper.exe", "Steam"),
    ("xnviewmp.exe", "XnView MP"),
    ("qbittorrent.exe", "qBittorrent"),
    ("zed.exe", "Zed"),
    ("resolve.exe", "DaVinci Resolve"),
    ("obs64.exe", "OBS Studio"),
    ("tradingview.exe", "TradingView"),
    ("slack.exe", "Slack"),
    ("obsidian.exe", "Obsidian"),
    ("signal.exe", "Signal"),
    ("element.exe", "Element"),
    ("termius.exe", "Termius"),
    ("vscodium.exe", "VSCodium"),
    // Linux processes.
    ("chrome", "Google Chrome"),
    ("chromium", "Chromium"),
    ("chromium-browser", "Chromium"),
    ("msedge", "Microsoft Edge"),
    ("vivaldi-bin", "Vivaldi"),
    ("brave", "Brave"),
    ("yandex_browser", "Yandex Browser"),
    ("opera", "Opera"),
    ("firefox", "Mozilla Firefox"),
    ("firefox-bin", "Mozilla Firefox"),
    ("thunderbird", "Mozilla Thunderbird"),
    ("telegram", "Telegram"),
    ("telegram-desktop", "Telegram"),
    ("code", "Visual Studio Code"),
    ("codium", "VSCodium"),
    ("discord", "Discord"),
    ("slack", "Slack"),
    ("obsidian", "Obsidian"),
    ("signal-desktop", "Signal"),
    ("element-desktop", "Element"),
    ("tradingview", "TradingView"),
    ("termius-app", "Termius"),
    ("steam", "Steam"),
    ("steamwebhelper", "Steam"),
];

static ITEMS: &[Item] = &[
    // --- temporary files -------------------------------------------------
    Item {
        id: "temp_user",
        group: "temp",
        default_on: true,
        keys: &[],
        targets: &[
            tree(Base::LocalAppData, "Temp", DAY),
            // A Store program's own.
            tree(Base::LocalAppData, r"Packages\*\AC\Temp", DAY),
        ],
    },
    Item {
        id: "temp_windows",
        group: "temp",
        default_on: true,
        keys: &[],
        targets: &[
            tree(Base::Windows, "Temp", DAY),
            // The services' own, LocalService's and NetworkService's among them.
            tree(Base::Windows, r"ServiceProfiles\*\AppData\Local\Temp", DAY),
            tree(
                Base::Windows,
                r"System32\config\systemprofile\AppData\Local\Temp",
                DAY,
            ),
            tree(
                Base::Windows,
                r"SysWOW64\config\systemprofile\AppData\Local\Temp",
                DAY,
            ),
        ],
    },
    Item {
        id: "recycle_bin",
        group: "temp",
        default_on: true,
        keys: &[],
        targets: &[Target {
            base: Base::RecycleBin,
            path: "",
            masks: &[],
            recursive: true,
            min_age_hours: 0,
            keep: &["desktop.ini"],
            programs: &[],
            trim: None,
        }],
    },
    // --- reports, dumps and logs -----------------------------------------
    Item {
        id: "error_reports",
        group: "reports",
        default_on: true,
        keys: &[],
        targets: &[
            tree(Base::ProgramData, r"Microsoft\Windows\WER\ReportArchive", 0),
            tree(Base::ProgramData, r"Microsoft\Windows\WER\ReportQueue", 0),
            tree(Base::ProgramData, r"Microsoft\Windows\WER\Temp", DAY),
            tree(Base::LocalAppData, r"Microsoft\Windows\WER", 0),
        ],
    },
    Item {
        id: "crash_dumps",
        group: "reports",
        default_on: true,
        keys: &[],
        targets: &[
            files(Base::Windows, "Minidump", &["*.dmp"], 0),
            files(Base::Windows, "", &["MEMORY.DMP"], 0),
            files(Base::LocalAppData, "CrashDumps", &["*.dmp"], 0),
            // Windows' reports of a driver or the kernel in trouble: gigabytes at times.
            Target {
                masks: &["*.dmp"],
                ..tree(Base::Windows, "LiveKernelReports", 0)
            },
        ],
    },
    Item {
        id: "windows_logs",
        group: "reports",
        default_on: true,
        keys: &[],
        targets: &[
            files(Base::Windows, r"Logs\CBS", &["*.log", "*.cab"], WEEK),
            files(Base::Windows, r"Logs\DISM", &["*.log"], WEEK),
            files(Base::Windows, r"Logs\WindowsUpdate", &["*.etl"], WEEK),
            tree(Base::Windows, r"Logs\waasmedic", WEEK),
            tree(Base::Windows, r"Logs\SIH", WEEK),
            tree(Base::Windows, r"Logs\NetSetup", WEEK),
            tree(Base::Windows, r"Logs\MoSetup", WEEK),
            files(Base::Windows, "Panther", &["*.log"], WEEK),
            files(Base::Windows, "debug", &["*.log"], WEEK),
            tree(Base::ProgramData, r"USOShared\Logs", WEEK),
            // What another cleaner still found here after ours (16.11.2026),
            // the safe part of it. Not taken, on purpose: the ESE journals of
            // live databases (catroot2, SoftwareDistribution\DataStore,
            // WebCache), the running ETW sessions (LogFiles\WMI\*.etl,
            // RtBackup), Measured Boot and setupapi.dev.log.
            tree(Base::Windows, r"debug\WIA", WEEK),
            files(
                Base::Windows,
                "",
                &["PFRO.log", "setupact.log", "setuperr.log"],
                WEEK,
            ),
            files(Base::Windows, "Logs", &["StorGroupPolicy.log"], WEEK),
            tree(Base::Windows, r"System32\LogFiles\setupcln", WEEK),
            // Rotated generations only (`NtfsLog.etl.006`); the session's own
            // file is open.
            files(
                Base::Windows,
                r"System32\LogFiles\WMI",
                &["*.etl.???"],
                WEEK,
            ),
            files(
                Base::Windows,
                "SoftwareDistribution",
                &["ReportingEvents.log"],
                WEEK,
            ),
            files(Base::Windows, r"Performance\WinSAT", &["winsat.log"], WEEK),
            files(
                Base::Windows,
                r"Microsoft.NET\Framework\v4.0.30319",
                &["ngen.log", "ngen_service.log"],
                WEEK,
            ),
            files(
                Base::Windows,
                r"Microsoft.NET\Framework64\v4.0.30319",
                &["ngen.log", "ngen_service.log"],
                WEEK,
            ),
            files(
                Base::Windows,
                r"ServiceProfiles\NetworkService\AppData\Local\Microsoft\Windows\DeliveryOptimization\Logs",
                &["*.etl"],
                WEEK,
            ),
            files(
                Base::ProgramData,
                r"Microsoft\Windows\Power Efficiency Diagnostics",
                &["*.etl"],
                WEEK,
            ),
        ],
    },
    // --- caches ------------------------------------------------------------
    Item {
        id: "inet_cache",
        group: "caches",
        default_on: true,
        keys: &[],
        targets: &[tree(Base::LocalAppData, r"Microsoft\Windows\INetCache", 0)],
    },
    Item {
        id: "shader_cache",
        group: "caches",
        default_on: true,
        keys: &[],
        targets: &[
            tree(Base::LocalAppData, "D3DSCache", 0),
            tree(Base::LocalAppData, r"NVIDIA\DXCache", 0),
            tree(Base::LocalAppData, r"NVIDIA\GLCache", 0),
            tree(Base::LocalAppData, r"AMD\DxCache", 0),
            tree(Base::LocalAppData, r"AMD\DxcCache", 0),
            tree(Base::LocalAppData, r"AMD\GLCache", 0),
            // Where newer NVIDIA drivers and Intel's keep them.
            tree(Base::LocalLowAppData, r"NVIDIA\PerDriverVersion\DXCache", 0),
            tree(Base::LocalLowAppData, r"NVIDIA\PerDriverVersion\GLCache", 0),
            tree(Base::LocalLowAppData, r"Intel\ShaderCache", 0),
            tree(Base::ProgramData, r"NVIDIA Corporation\NV_Cache", 0),
        ],
    },
    Item {
        id: "rdp_cache",
        group: "caches",
        default_on: true,
        keys: &[],
        targets: &[of_program(
            tree(
                Base::LocalAppData,
                r"Microsoft\Terminal Server Client\Cache",
                0,
            ),
            &["mstsc.exe"],
        )],
    },
    // Revocation lists and certificates CryptoAPI fetched: fetched again when
    // asked for. Hundreds of small files in each profile and the services'.
    Item {
        id: "cert_cache",
        group: "caches",
        default_on: true,
        keys: &[],
        targets: &[
            tree(Base::LocalLowAppData, r"Microsoft\CryptnetUrlCache", DAY),
            tree(
                Base::Windows,
                r"System32\config\systemprofile\AppData\LocalLow\Microsoft\CryptnetUrlCache",
                DAY,
            ),
            tree(
                Base::Windows,
                r"ServiceProfiles\*\AppData\LocalLow\Microsoft\CryptnetUrlCache",
                DAY,
            ),
        ],
    },
    Item {
        id: "thumbnails",
        group: "caches",
        default_on: false,
        keys: &[],
        targets: &[files(
            Base::LocalAppData,
            r"Microsoft\Windows\Explorer",
            &["thumbcache_*.db", "iconcache_*.db"],
            0,
        )],
    },
    Item {
        id: "prefetch",
        group: "caches",
        default_on: false,
        keys: &[],
        targets: &[files(Base::Windows, "Prefetch", &["*.pf"], 0)],
    },
    // --- Windows traces ----------------------------------------------------
    //
    // What a user opened, typed and connected to. Nothing here frees space,
    // and the lists are the user's own convenience: off unless chosen.
    Item {
        id: "recent_docs",
        group: "traces",
        default_on: false,
        targets: &[files(
            Base::RoamingAppData,
            r"Microsoft\Windows\Recent",
            &["*.lnk"],
            0,
        )],
        keys: &[
            reg(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\RecentDocs",
                true,
            ),
            reg(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\ComDlg32\OpenSavePidlMRU",
                true,
            ),
            reg(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\ComDlg32\OpenSaveMRU",
                true,
            ),
            reg(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\ComDlg32\LastVisitedPidlMRU",
                false,
            ),
            reg(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\ComDlg32\LastVisitedPidlMRULegacy",
                false,
            ),
        ],
    },
    Item {
        id: "jump_lists",
        group: "traces",
        default_on: false,
        targets: &[
            Target {
                base: Base::RoamingAppData,
                path: r"Microsoft\Windows\Recent\AutomaticDestinations",
                masks: &["*.automaticDestinations-ms"],
                recursive: false,
                min_age_hours: 0,
                // Explorer's: the folders pinned to Quick access.
                keep: &[
                    "f01b4d95cf55d32a.automaticDestinations-ms",
                    "5f7b5f1e01b83767.automaticDestinations-ms",
                ],
                programs: &[],
                trim: None,
            },
            files(
                Base::RoamingAppData,
                r"Microsoft\Windows\Recent\CustomDestinations",
                &["*.customDestinations-ms"],
                0,
            ),
        ],
        keys: &[],
    },
    Item {
        id: "run_history",
        group: "traces",
        default_on: false,
        targets: &[],
        keys: &[
            reg(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\RunMRU",
                false,
            ),
            reg(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\TypedPaths",
                false,
            ),
            reg(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\WordWheelQuery",
                true,
            ),
        ],
    },
    // How often and when each program was started — what «Пуск» counts its
    // most used ones from. The `Count` values only; the GUID keys stay.
    Item {
        id: "user_assist",
        group: "traces",
        default_on: false,
        targets: &[],
        keys: &[reg(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\UserAssist\*\Count",
            false,
        )],
    },
    Item {
        id: "rdp_history",
        group: "traces",
        default_on: false,
        // The last connection's settings; the window makes a new one.
        targets: &[files(Base::Profile, "Documents", &["Default.rdp"], 0)],
        keys: &[
            RegTarget {
                path: r"Software\Microsoft\Terminal Server Client\Default",
                values: &["MRU*"],
                subkeys: false,
                programs: &["mstsc.exe"],
            },
            reg(r"Software\Microsoft\Terminal Server Client\Servers", true),
        ],
    },
    // --- programs ------------------------------------------------------------
    //
    // Each a program's own folder or key, never the program's settings: next
    // to DaVinci Resolve's logs lies its project library, next to Notepad++'s
    // history its unsaved documents — only the named folders go. A program
    // that keeps the list in memory and writes it back on closing is asked
    // to be closed first.
    Item {
        id: "office_recent",
        group: "programs",
        default_on: false,
        targets: &[of_program(
            files(
                Base::RoamingAppData,
                r"Microsoft\Office\Recent",
                &["*.lnk"],
                0,
            ),
            OFFICE,
        )],
        // `Item N` only: beside them are the places pinned to the list.
        keys: &[
            reg_of(
                r"Software\Microsoft\Office\*\*\File MRU",
                &["Item *"],
                false,
                OFFICE,
            ),
            reg_of(
                r"Software\Microsoft\Office\*\*\Place MRU",
                &["Item *"],
                false,
                OFFICE,
            ),
            reg_of(
                r"Software\Microsoft\Office\*\*\User MRU\*\File MRU",
                &["Item *"],
                false,
                OFFICE,
            ),
            reg_of(
                r"Software\Microsoft\Office\*\*\User MRU\*\Place MRU",
                &["Item *"],
                false,
                OFFICE,
            ),
        ],
    },
    Item {
        id: "apps_recent",
        group: "programs",
        default_on: false,
        // MPC-HC's playlist of what was last played.
        targets: &[of_program(
            files(Base::RoamingAppData, "MPC-HC", &["default.mpcpl"], 0),
            MPC_HC,
        )],
        keys: &[
            reg_of(
                r"Software\Microsoft\Windows\CurrentVersion\Applets\Paint\Recent File List",
                &[],
                false,
                PAINT,
            ),
            reg_of(
                r"Software\Microsoft\Windows\CurrentVersion\Applets\Wordpad\Recent File List",
                &[],
                false,
                WORDPAD,
            ),
            reg_of(
                r"Software\Microsoft\Windows\CurrentVersion\Applets\Regedit",
                &["LastKey"],
                false,
                REGEDIT,
            ),
            reg_of(
                r"Software\Microsoft\MediaPlayer\Player\RecentFileList",
                &[],
                false,
                MEDIA_PLAYER,
            ),
            reg_of(
                r"Software\Microsoft\MediaPlayer\Player\RecentURLList",
                &[],
                false,
                MEDIA_PLAYER,
            ),
            reg_of(
                r"Software\MPC-HC\MPC-HC\Recent File List",
                &[],
                false,
                MPC_HC,
            ),
            // A subkey per file watched, with where it stopped.
            reg_of(
                r"Software\MPC-HC\MPC-HC\MediaHistory",
                &["LastAdded"],
                true,
                MPC_HC,
            ),
            reg_of(r"Software\MPC-HC\MPC-HC\PlaylistHistory", &[], true, MPC_HC),
            // The folders it went through; its folder shortcuts stay.
            reg_of(
                r"Software\7-Zip\FM",
                &["FolderHistory", "CopyHistory", "PanelPath0", "PanelPath1"],
                false,
                SEVEN_ZIP,
            ),
            reg_of(
                r"Software\7-Zip\Compression",
                &["ArcHistory"],
                false,
                SEVEN_ZIP,
            ),
            reg_of(
                r"Software\7-Zip\Extraction",
                &["PathHistory"],
                false,
                SEVEN_ZIP,
            ),
            reg_of(r"Software\WinRAR\ArcHistory", &[], false, WINRAR),
            reg_of(r"Software\WinRAR\DialogEditHistory", &[], true, WINRAR),
            reg_of(
                r"Software\Adobe\*\DC\AVGeneral\cRecentFiles",
                &[],
                true,
                ACROBAT,
            ),
            reg_of(
                r"Software\Adobe\*\DC\AVGeneral\cRecentFolders",
                &[],
                true,
                ACROBAT,
            ),
        ],
    },
    Item {
        id: "app_caches",
        group: "programs",
        default_on: true,
        targets: &[
            of_program(
                files(Base::RoamingAppData, "XnViewMP", &["Thumb.db"], 0),
                XNVIEW,
            ),
            of_program(tree(Base::RoamingAppData, r"discord\Cache", 0), DISCORD),
            of_program(
                tree(Base::RoamingAppData, r"discord\Code Cache", 0),
                DISCORD,
            ),
            of_program(tree(Base::RoamingAppData, r"discord\GPUCache", 0), DISCORD),
            of_program(tree(Base::RoamingAppData, r"Code\Cache", 0), VS_CODE),
            of_program(tree(Base::RoamingAppData, r"Code\CachedData", 0), VS_CODE),
            of_program(tree(Base::RoamingAppData, r"Code\Code Cache", 0), VS_CODE),
            of_program(tree(Base::RoamingAppData, r"Code\GPUCache", 0), VS_CODE),
            of_program(tree(Base::LocalAppData, r"Steam\htmlcache", 0), STEAM),
        ],
        keys: &[],
    },
    Item {
        id: "telegram_cache",
        group: "programs",
        default_on: false,
        // Every account's (`user_data`, `user_data#2`).
        targets: &[
            of_program(
                tree(
                    Base::RoamingAppData,
                    r"Telegram Desktop\tdata\user_data*\cache",
                    0,
                ),
                TELEGRAM,
            ),
            of_program(
                tree(
                    Base::RoamingAppData,
                    r"Telegram Desktop\tdata\user_data*\media_cache",
                    0,
                ),
                TELEGRAM,
            ),
            // The mini apps' browser.
            of_program(
                tree(
                    Base::RoamingAppData,
                    r"Telegram Desktop\tdata\user_data*\wvbots",
                    0,
                ),
                TELEGRAM,
            ),
        ],
        keys: &[],
    },
    Item {
        id: "dev_caches",
        group: "programs",
        default_on: false,
        targets: &[
            tree(Base::LocalAppData, r"npm-cache\_cacache", 0),
            tree(Base::LocalAppData, r"pip\cache", 0),
            tree(Base::LocalAppData, r"Yarn\Cache", 0),
            tree(Base::LocalAppData, r"NuGet\v3-cache", 0),
            tree(Base::RoamingAppData, r"npm-cache\_cacache", 0),
            // Only uv's cache: its Python and tools are in `Roaming\uv`.
            tree(Base::LocalAppData, r"uv\cache", 0),
            tree(Base::LocalAppData, "go-build", 0),
            tree(Base::Profile, r".cargo\registry\cache", 0),
            tree(Base::Profile, r".gradle\caches", 0),
        ],
        keys: &[],
    },
    Item {
        id: "app_updaters",
        group: "programs",
        default_on: false,
        // What Electron programs download to update themselves.
        targets: &[tree(Base::LocalAppData, "*-updater", DAY)],
        keys: &[],
    },
    Item {
        id: "app_logs",
        group: "programs",
        default_on: true,
        targets: &[
            of_program(
                tree(Base::LocalAppData, r"qBittorrent\logs", WEEK),
                QBITTORRENT,
            ),
            of_program(tree(Base::LocalAppData, r"Zed\logs", WEEK), ZED),
            of_program(tree(Base::LocalAppData, r"Zed\hang_traces", WEEK), ZED),
            of_program(
                tree(
                    Base::ProgramData,
                    r"Blackmagic Design\DaVinci Resolve\Support\logs",
                    WEEK,
                ),
                RESOLVE,
            ),
            of_program(
                tree(
                    Base::RoamingAppData,
                    r"Blackmagic Design\DaVinci Resolve\Support\logs",
                    WEEK,
                ),
                RESOLVE,
            ),
            of_program(tree(Base::RoamingAppData, r"obs-studio\logs", WEEK), OBS),
            of_program(tree(Base::RoamingAppData, r"obs-studio\crashes", WEEK), OBS),
            tree(Base::LocalAppData, r"npm-cache\_logs", WEEK),
        ],
        keys: &[],
    },
    Item {
        id: "driver_installers",
        group: "programs",
        default_on: false,
        targets: &[
            // What the NVIDIA installer unpacks before it installs.
            tree(Base::SystemDrive, r"NVIDIA\DisplayDriver", DAY),
            // What AMD's unpacks.
            tree(Base::SystemDrive, "AMD", DAY),
            // The driver packages it downloaded; each in its own folder.
            tree(Base::ProgramData, r"NVIDIA Corporation\Downloader\*", DAY),
        ],
        keys: &[],
    },
    // --- Windows updates and components ------------------------------------
    //
    // Only the download folder: beside it, `DataStore` is the update history.
    Item {
        id: "update_cleanup",
        group: "windows",
        default_on: false,
        targets: &[Target {
            base: Base::ComponentStore,
            ..handler("")
        }],
        keys: &[],
    },
    Item {
        id: "previous_windows",
        group: "windows",
        default_on: false,
        targets: &[handler("Previous Installations")],
        keys: &[],
    },
    Item {
        id: "delivery_optimization",
        group: "windows",
        default_on: true,
        targets: &[handler("Delivery Optimization Files")],
        keys: &[],
    },
    Item {
        id: "setup_files",
        group: "windows",
        default_on: true,
        targets: &[
            handler("Temporary Setup Files"),
            handler("Windows Upgrade Log Files"),
            handler("Windows Reset Log Files"),
            handler("Upgrade Discarded Files"),
        ],
        keys: &[],
    },
    Item {
        id: "defender_files",
        group: "windows",
        default_on: true,
        targets: &[handler("Windows Defender")],
        keys: &[],
    },
    Item {
        id: "driver_packages",
        group: "windows",
        default_on: false,
        targets: &[handler("Device Driver Packages")],
        keys: &[],
    },
    Item {
        id: "windows_esd",
        group: "windows",
        default_on: false,
        targets: &[handler("Windows ESD installation files")],
        keys: &[],
    },
    Item {
        id: "last_good",
        group: "windows",
        default_on: false,
        keys: &[],
        targets: &[
            tree(Base::Windows, "LastGood", WEEK),
            tree(Base::Windows, "LastGood.Tmp", WEEK),
        ],
    },
    Item {
        id: "update_cache",
        group: "windows",
        default_on: true,
        targets: &[tree(Base::Windows, r"SoftwareDistribution\Download", DAY)],
        keys: &[],
    },
    // --- junk by masks -----------------------------------------------------
    Item {
        id: "junk",
        group: "junk",
        default_on: false,
        targets: &[tree(Base::Junk, "", 0)],
        keys: &[],
    },
];

// --- browsers ---------------------------------------------------------------
//
// One list of browsers, the items built from it: every Chromium browser keeps
// its profiles the same way (`User Data\<profile>\…`), every Gecko one as
// `Profiles\<profile>\…`. Passwords (`Login Data`) and autofill (`Web Data`,
// which also holds the search engines) are not touched at all; Firefox's
// history shares `places.sqlite` with the bookmarks, so it is not removed
// either — that needs the database edited, not deleted.

/// How a browser lays out its profiles.
#[derive(Debug, Clone, Copy)]
enum Layout {
    /// `User Data\<profile>` below local application data.
    Chromium { user_data: &'static str },
    /// One profile in roaming data, its cache in local data (Opera).
    Opera { dir: &'static str },
    /// `Profiles\<profile>` below both local (cache) and roaming data.
    Gecko { dir: &'static str },
}

#[derive(Debug)]
struct Browser {
    /// As the window names it when it has to be closed.
    name: &'static str,
    exe: &'static str,
    layout: Layout,
}

static BROWSERS: [Browser; 9] = [
    Browser {
        name: "Google Chrome",
        exe: "chrome.exe",
        layout: Layout::Chromium {
            user_data: r"Google\Chrome\User Data",
        },
    },
    Browser {
        name: "Microsoft Edge",
        exe: "msedge.exe",
        layout: Layout::Chromium {
            user_data: r"Microsoft\Edge\User Data",
        },
    },
    Browser {
        name: "Vivaldi",
        exe: "vivaldi.exe",
        layout: Layout::Chromium {
            user_data: r"Vivaldi\User Data",
        },
    },
    Browser {
        name: "Brave",
        exe: "brave.exe",
        layout: Layout::Chromium {
            user_data: r"BraveSoftware\Brave-Browser\User Data",
        },
    },
    Browser {
        name: "Yandex Browser",
        exe: "browser.exe",
        layout: Layout::Chromium {
            user_data: r"Yandex\YandexBrowser\User Data",
        },
    },
    Browser {
        name: "Opera",
        exe: "opera.exe",
        layout: Layout::Opera {
            dir: r"Opera Software\Opera Stable",
        },
    },
    Browser {
        name: "Opera GX",
        exe: "opera.exe",
        layout: Layout::Opera {
            dir: r"Opera Software\Opera GX Stable",
        },
    },
    Browser {
        name: "Mozilla Firefox",
        exe: "firefox.exe",
        layout: Layout::Gecko {
            dir: r"Mozilla\Firefox\Profiles",
        },
    },
    Browser {
        name: "Mozilla Thunderbird",
        exe: "thunderbird.exe",
        layout: Layout::Gecko {
            dir: r"Thunderbird\Profiles",
        },
    },
];

/// Chromium's history database and its journal: removed, or cut down to
/// the last days ([`Trim::ChromiumHistory`]) — then both stay as they are
/// but for the old rows.
pub(crate) const CHROMIUM_HISTORY_DB: &[&str] =
    &["History", "History-journal", "History-wal", "History-shm"];
/// What is derived from the history (visited links, most visited, the
/// address bar's suggestions): removed either way, the browser rebuilds it.
pub(crate) const CHROMIUM_HISTORY: &[&str] = &[
    "Visited Links",
    "Top Sites",
    "Top Sites-journal",
    "Shortcuts",
    "Shortcuts-journal",
    "Network Action Predictor",
    "Network Action Predictor-journal",
    // The icons of sites, by the addresses of the pages visited.
    "Favicons",
    "Favicons-journal",
];
pub(crate) const CHROMIUM_COOKIES: &[&str] = &["Cookies", "Cookies-journal"];
/// Sessions of browsers that kept them in the profile folder itself.
pub(crate) const CHROMIUM_OLD_SESSIONS: &[&str] = &[
    "Current Session",
    "Current Tabs",
    "Last Session",
    "Last Tabs",
];
pub(crate) const GECKO_COOKIES: &[&str] = &[
    "cookies.sqlite",
    "cookies.sqlite-wal",
    "cookies.sqlite-shm",
    "cookies.sqlite-journal",
];
pub(crate) const GECKO_SESSION: &[&str] = &["sessionstore.jsonlz4"];

/// A path made once and kept for the life of the program, as the targets'
/// `&'static` paths are.
pub(crate) fn keep_path(path: String) -> &'static str {
    Box::leak(path.into_boxed_str())
}

fn of(b: &'static Browser, base: Base, path: String, masks: &'static [&'static str]) -> Target {
    Target {
        base,
        path: keep_path(path),
        masks,
        recursive: masks.is_empty(),
        min_age_hours: 0,
        keep: &[],
        programs: std::slice::from_ref(&b.exe),
        trim: None,
    }
}

/// A history database target that is cut down, not removed, when the last
/// days are kept.
fn trimmed(t: Target) -> Target {
    Target {
        trim: Some(Trim::ChromiumHistory),
        ..t
    }
}

fn browser_items() -> Vec<Item> {
    let (mut cache, mut history, mut cookies, mut sessions, mut crashes) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for b in &BROWSERS {
        match b.layout {
            Layout::Chromium { user_data } => {
                let local = Base::LocalAppData;
                let profile = format!(r"{user_data}\*");
                for sub in [
                    "Cache",
                    "Code Cache",
                    "GPUCache",
                    "DawnGraphiteCache",
                    "DawnWebGPUCache",
                    r"Service Worker\CacheStorage",
                    r"Service Worker\ScriptCache",
                ] {
                    cache.push(of(b, local, format!(r"{profile}\{sub}"), &[]));
                }
                for sub in [
                    "ShaderCache",
                    "GrShaderCache",
                    "GraphiteDawnCache",
                    "GPUPersistentCache",
                    "component_crx_cache",
                    "extensions_crx_cache",
                ] {
                    cache.push(of(b, local, format!(r"{user_data}\{sub}"), &[]));
                }
                history.push(trimmed(of(b, local, profile.clone(), CHROMIUM_HISTORY_DB)));
                history.push(of(b, local, profile.clone(), CHROMIUM_HISTORY));
                cookies.push(of(
                    b,
                    local,
                    format!(r"{profile}\Network"),
                    CHROMIUM_COOKIES,
                ));
                cookies.push(of(b, local, profile.clone(), CHROMIUM_COOKIES));
                sessions.push(of(b, local, format!(r"{profile}\Sessions"), &[]));
                sessions.push(of(b, local, profile, CHROMIUM_OLD_SESSIONS));
                crashes.push(of(b, local, format!(r"{user_data}\Crashpad\reports"), &[]));
            }
            Layout::Opera { dir } => {
                let roaming = Base::RoamingAppData;
                cache.push(of(b, Base::LocalAppData, format!(r"{dir}\Cache"), &[]));
                for sub in [
                    "Code Cache",
                    "GPUCache",
                    "ShaderCache",
                    r"Service Worker\CacheStorage",
                ] {
                    cache.push(of(b, roaming, format!(r"{dir}\{sub}"), &[]));
                }
                history.push(trimmed(of(
                    b,
                    roaming,
                    dir.to_string(),
                    CHROMIUM_HISTORY_DB,
                )));
                history.push(of(b, roaming, dir.to_string(), CHROMIUM_HISTORY));
                cookies.push(of(b, roaming, format!(r"{dir}\Network"), CHROMIUM_COOKIES));
                cookies.push(of(b, roaming, dir.to_string(), CHROMIUM_COOKIES));
                sessions.push(of(b, roaming, format!(r"{dir}\Sessions"), &[]));
            }
            Layout::Gecko { dir } => {
                let profile = format!(r"{dir}\*");
                for sub in ["cache2", "startupCache", "thumbnails"] {
                    cache.push(of(b, Base::LocalAppData, format!(r"{profile}\{sub}"), &[]));
                }
                let roaming = Base::RoamingAppData;
                cookies.push(of(b, roaming, profile.clone(), GECKO_COOKIES));
                sessions.push(of(b, roaming, profile.clone(), GECKO_SESSION));
                sessions.push(of(
                    b,
                    roaming,
                    format!(r"{profile}\sessionstore-backups"),
                    &[],
                ));
                // `Crash Reports` is beside `Profiles`.
                let app = dir.rsplit_once('\\').map_or(dir, |(app, _)| app);
                for sub in ["pending", "submitted"] {
                    crashes.push(of(b, roaming, format!(r"{app}\Crash Reports\{sub}"), &[]));
                }
                crashes.push(of(b, roaming, format!(r"{profile}\minidumps"), &[]));
                // The crash helper's log beside them; its `glean` state stays.
                crashes.push(of(b, roaming, format!(r"{app}\Crash Reports"), &["*.log"]));
            }
        }
    }
    let item = |id, default_on, targets: Vec<Target>| Item {
        id,
        group: "browsers",
        default_on,
        targets: Box::leak(targets.into_boxed_slice()),
        keys: &[],
    };
    vec![
        item("browser_cache", true, cache),
        item("browser_history", false, history),
        item("browser_cookies", false, cookies),
        item("browser_sessions", false, sessions),
        item("browser_crashes", true, crashes),
    ]
}

/// The name of the program behind `exe` (`chrome.exe` → «Google Chrome»).
pub fn program_name(exe: &str) -> &str {
    BROWSERS
        .iter()
        .map(|b| (b.exe, b.name))
        .chain(PROGRAM_NAMES.iter().copied())
        .find(|(e, _)| e.eq_ignore_ascii_case(exe))
        .map(|(_, name)| name)
        .unwrap_or(exe)
}

static LINUX_CATALOG: std::sync::LazyLock<Vec<Item>> = std::sync::LazyLock::new(|| {
    let mut all = crate::catalog_linux::ITEMS.to_vec();
    all.extend(crate::catalog_linux::program_items());
    all.extend(crate::catalog_linux::browser_items());
    all
});

/// Linux's catalogue, whatever this system is (its tests run anywhere).
pub fn linux_catalog() -> &'static [Item] {
    &LINUX_CATALOG
}

/// Electron programs on Windows: their folder in roaming data and their processes.
const ELECTRON: &[(&str, &[&str])] = &[
    ("TradingView", &["tradingview.exe"]),
    ("Slack", &["slack.exe"]),
    ("obsidian", &["obsidian.exe"]),
    ("Signal", &["signal.exe"]),
    ("Element", &["element.exe"]),
    ("Termius", &["termius.exe"]),
    ("VSCodium", &["vscodium.exe"]),
];
/// Chromium's caches inside such a folder; its storage, cookies and settings stay.
const ELECTRON_CACHES: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
];

fn electron_caches() -> Vec<Target> {
    ELECTRON
        .iter()
        .flat_map(|(dir, programs)| {
            ELECTRON_CACHES.iter().map(move |sub| {
                let path = keep_path(format!(r"{dir}\{sub}"));
                of_program(tree(Base::RoamingAppData, path, 0), programs)
            })
        })
        .collect()
}

static CATALOG: std::sync::LazyLock<Vec<Item>> = std::sync::LazyLock::new(|| {
    let mut all = ITEMS.to_vec();
    if let Some(caches) = all.iter_mut().find(|i| i.id == "app_caches") {
        let mut targets = caches.targets.to_vec();
        targets.extend(electron_caches());
        caches.targets = Box::leak(targets.into_boxed_slice());
    }
    all.extend(browser_items());
    all
});

/// Everything that can be cleaned on this system. Empty on Linux for now
/// (PLAN §6б: Linux after Windows).
pub fn catalog() -> &'static [Item] {
    if cfg!(windows) || cfg!(test) {
        &CATALOG
    } else if cfg!(target_os = "linux") {
        &LINUX_CATALOG
    } else {
        &[]
    }
}

pub fn item(id: &str) -> Option<&'static Item> {
    catalog().iter().find(|i| i.id == id)
}

/// The item's name in the window.
pub fn label(id: &str) -> String {
    label_both(id).current().to_string()
}

/// The item's name in both languages — for the history, which a window in
/// the other language may read later.
pub fn label_both(id: &str) -> Localized {
    match id {
        "temp_user" => tr_both!("cleanup.temp_user"),
        "temp_windows" => tr_both!("cleanup.temp_windows"),
        "recycle_bin" => tr_both!("cleanup.recycle_bin"),
        "error_reports" => tr_both!("cleanup.error_reports"),
        "crash_dumps" => tr_both!("cleanup.crash_dumps"),
        "windows_logs" => tr_both!("cleanup.windows_logs"),
        "inet_cache" => tr_both!("cleanup.inet_cache"),
        "shader_cache" => tr_both!("cleanup.shader_cache"),
        "thumbnails" => tr_both!("cleanup.thumbnails"),
        "cert_cache" => tr_both!("cleanup.cert_cache"),
        "prefetch" => tr_both!("cleanup.prefetch"),
        "rdp_cache" => tr_both!("cleanup.rdp_cache"),
        "last_good" => tr_both!("cleanup.last_good"),
        "browser_cache" => tr_both!("cleanup.browser_cache"),
        "browser_history" => tr_both!("cleanup.browser_history"),
        "browser_cookies" => tr_both!("cleanup.browser_cookies"),
        "browser_sessions" => tr_both!("cleanup.browser_sessions"),
        "browser_crashes" => tr_both!("cleanup.browser_crashes"),
        "recent_docs" => tr_both!("cleanup.recent_docs"),
        "jump_lists" => tr_both!("cleanup.jump_lists"),
        "run_history" => tr_both!("cleanup.run_history"),
        "user_assist" => tr_both!("cleanup.user_assist"),
        "rdp_history" => tr_both!("cleanup.rdp_history"),
        "office_recent" => tr_both!("cleanup.office_recent"),
        "apps_recent" => tr_both!("cleanup.apps_recent"),
        "app_caches" | "app_caches_linux" => tr_both!("cleanup.app_caches"),
        "telegram_cache" => tr_both!("cleanup.telegram_cache"),
        "dev_caches" => tr_both!("cleanup.dev_caches"),
        "app_logs" => tr_both!("cleanup.app_logs"),
        "driver_installers" => tr_both!("cleanup.driver_installers"),
        "app_updaters" => tr_both!("cleanup.app_updaters"),
        "junk" => tr_both!("cleanup.junk"),
        "update_cache" => tr_both!("cleanup.update_cache"),
        "apt_cache" => tr_both!("cleanup.apt_cache"),
        "rotated_logs" => tr_both!("cleanup.rotated_logs"),
        "journal" => tr_both!("cleanup.journal"),
        "linux_crashes" => tr_both!("cleanup.linux_crashes"),
        "snap_old" => tr_both!("cleanup.snap_old"),
        "flatpak_unused" => tr_both!("cleanup.flatpak_unused"),
        "snap_cache" => tr_both!("cleanup.snap_cache"),
        "apt_autoremove" => tr_both!("cleanup.apt_autoremove"),
        "apt_lists" => tr_both!("cleanup.apt_lists"),
        "trash" => tr_both!("cleanup.trash"),
        "thumbs" => tr_both!("cleanup.thumbs"),
        "mesa_cache" => tr_both!("cleanup.mesa_cache"),
        "font_cache" => tr_both!("cleanup.font_cache"),
        "dev_caches_linux" => tr_both!("cleanup.dev_caches_linux"),
        "editor_junk" => tr_both!("cleanup.editor_junk"),
        "recent_files" => tr_both!("cleanup.recent_files"),
        "update_cleanup" => tr_both!("cleanup.update_cleanup"),
        "previous_windows" => tr_both!("cleanup.previous_windows"),
        "delivery_optimization" => tr_both!("cleanup.delivery_optimization"),
        "setup_files" => tr_both!("cleanup.setup_files"),
        "defender_files" => tr_both!("cleanup.defender_files"),
        "driver_packages" => tr_both!("cleanup.driver_packages"),
        "windows_esd" => tr_both!("cleanup.windows_esd"),
        _ => Localized::plain(id),
    }
}

/// What the item is and what removing it means.
pub fn about(id: &str) -> String {
    match id {
        "temp_user" => tr!("cleanup.temp_user_about"),
        "temp_windows" => tr!("cleanup.temp_windows_about"),
        "recycle_bin" => tr!("cleanup.recycle_bin_about"),
        "error_reports" => tr!("cleanup.error_reports_about"),
        "crash_dumps" => tr!("cleanup.crash_dumps_about"),
        "windows_logs" => tr!("cleanup.windows_logs_about"),
        "inet_cache" => tr!("cleanup.inet_cache_about"),
        "shader_cache" => tr!("cleanup.shader_cache_about"),
        "thumbnails" => tr!("cleanup.thumbnails_about"),
        "cert_cache" => tr!("cleanup.cert_cache_about"),
        "prefetch" => tr!("cleanup.prefetch_about"),
        "rdp_cache" => tr!("cleanup.rdp_cache_about"),
        "last_good" => tr!("cleanup.last_good_about"),
        "browser_cache" => tr!("cleanup.browser_cache_about"),
        "browser_history" => tr!("cleanup.browser_history_about"),
        "browser_cookies" => tr!("cleanup.browser_cookies_about"),
        "browser_sessions" => tr!("cleanup.browser_sessions_about"),
        "browser_crashes" => tr!("cleanup.browser_crashes_about"),
        "recent_docs" => tr!("cleanup.recent_docs_about"),
        "jump_lists" => tr!("cleanup.jump_lists_about"),
        "run_history" => tr!("cleanup.run_history_about"),
        "user_assist" => tr!("cleanup.user_assist_about"),
        "rdp_history" => tr!("cleanup.rdp_history_about"),
        "office_recent" => tr!("cleanup.office_recent_about"),
        "apps_recent" => tr!("cleanup.apps_recent_about"),
        "app_caches" => tr!("cleanup.app_caches_about"),
        "app_caches_linux" => tr!("cleanup.app_caches_linux_about"),
        "telegram_cache" => tr!("cleanup.telegram_cache_about"),
        "dev_caches" => tr!("cleanup.dev_caches_about"),
        "app_logs" => tr!("cleanup.app_logs_about"),
        "driver_installers" => tr!("cleanup.driver_installers_about"),
        "app_updaters" => tr!("cleanup.app_updaters_about"),
        "junk" if cfg!(target_os = "linux") => tr!("cleanup.junk_about_linux"),
        "junk" => tr!("cleanup.junk_about"),
        "update_cache" => tr!("cleanup.update_cache_about"),
        "apt_cache" => tr!("cleanup.apt_cache_about"),
        "rotated_logs" => tr!("cleanup.rotated_logs_about"),
        "journal" => tr!("cleanup.journal_about"),
        "linux_crashes" => tr!("cleanup.linux_crashes_about"),
        "snap_old" => tr!("cleanup.snap_old_about"),
        "flatpak_unused" => tr!("cleanup.flatpak_unused_about"),
        "snap_cache" => tr!("cleanup.snap_cache_about"),
        "apt_autoremove" => tr!("cleanup.apt_autoremove_about"),
        "apt_lists" => tr!("cleanup.apt_lists_about"),
        "trash" => tr!("cleanup.trash_about"),
        "thumbs" => tr!("cleanup.thumbs_about"),
        "mesa_cache" => tr!("cleanup.mesa_cache_about"),
        "font_cache" => tr!("cleanup.font_cache_about"),
        "dev_caches_linux" => tr!("cleanup.dev_caches_linux_about"),
        "editor_junk" => tr!("cleanup.editor_junk_about"),
        "recent_files" => tr!("cleanup.recent_files_about"),
        "update_cleanup" => tr!("cleanup.update_cleanup_about"),
        "previous_windows" => tr!("cleanup.previous_windows_about"),
        "delivery_optimization" => tr!("cleanup.delivery_optimization_about"),
        "setup_files" => tr!("cleanup.setup_files_about"),
        "defender_files" => tr!("cleanup.defender_files_about"),
        "driver_packages" => tr!("cleanup.driver_packages_about"),
        "windows_esd" => tr!("cleanup.windows_esd_about"),
        _ => return String::new(),
    }
    .into_owned()
}

/// A group's heading.
pub fn group_label(id: &str) -> String {
    match id {
        "temp" => tr!("cleanup.group_temp"),
        "reports" => tr!("cleanup.group_reports"),
        "caches" => tr!("cleanup.group_caches"),
        "browsers" => tr!("cleanup.group_browsers"),
        // On Linux the group holds only the desktop's recent files.
        "traces" if cfg!(target_os = "linux") => {
            tr!("cleanup.group_traces_linux")
        }
        "traces" => tr!("cleanup.group_traces"),
        "programs" => tr!("cleanup.group_programs"),
        "junk" => tr!("cleanup.group_junk"),
        "windows" => tr!("cleanup.group_windows"),
        "system" => tr!("cleanup.group_system"),
        _ => return id.to_string(),
    }
    .into_owned()
}

/// The catalogue as the window shows it.
#[derive(Debug, Clone, Serialize)]
pub struct GroupDto {
    pub id: &'static str,
    pub label: String,
    pub items: Vec<ItemDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemDto {
    pub id: &'static str,
    pub label: String,
    pub about: String,
    pub default_on: bool,
    pub per_user: bool,
    /// Never part of the automatic cleanup ([`Item::manual_only`]).
    pub manual_only: bool,
    /// Removed from an administrator's window only ([`Item::admin_only`]).
    pub admin_only: bool,
}

pub fn groups() -> Vec<GroupDto> {
    GROUPS
        .iter()
        .map(|g| GroupDto {
            id: g,
            label: group_label(g),
            items: catalog()
                .iter()
                .filter(|i| i.group == *g)
                .map(|i| ItemDto {
                    id: i.id,
                    label: label(i.id),
                    about: about(i.id),
                    default_on: i.default_on,
                    per_user: i.per_user(),
                    manual_only: i.manual_only(),
                    admin_only: i.admin_only(),
                })
                .collect(),
        })
        .filter(|g| !g.items.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_item_is_named_described_and_grouped() {
        let mut seen = std::collections::BTreeSet::new();
        for i in catalog() {
            assert!(seen.insert(i.id), "{} twice", i.id);
            assert!(GROUPS.contains(&i.group), "{}: group {}", i.id, i.group);
            assert_ne!(label(i.id), i.id, "{} has no name", i.id);
            assert!(!about(i.id).is_empty(), "{} has no description", i.id);
            assert!(
                !i.targets.is_empty() || !i.keys.is_empty(),
                "{} has no targets",
                i.id
            );
        }
        for g in GROUPS {
            assert_ne!(group_label(g), *g);
        }
    }

    /// No target is a whole place: a mask, or a folder below the base —
    /// never everything in the Windows folder or in ProgramData.
    #[test]
    fn no_target_is_a_whole_system_folder() {
        for i in catalog() {
            for t in i.targets {
                if matches!(
                    t.base,
                    Base::Windows | Base::ProgramData | Base::LocalAppData | Base::SystemDrive
                ) && t.path.is_empty()
                {
                    assert!(
                        !t.masks.is_empty() && !t.recursive,
                        "{}: the whole {:?} folder",
                        i.id,
                        t.base
                    );
                }
            }
        }
    }

    /// Passwords, bookmarks, autofill and Firefox's history-with-bookmarks
    /// are never a browser item's; every browser folder waits for its
    /// browser to be closed.
    #[test]
    fn browser_items_leave_passwords_bookmarks_and_autofill_alone() {
        const NEVER: &[&str] = &[
            "Login Data",
            "Web Data",
            "Bookmarks",
            "Preferences",
            "places.sqlite",
            "logins.json",
            "key4.db",
        ];
        for i in catalog().iter().filter(|i| i.group == "browsers") {
            for t in i.targets {
                assert!(
                    !t.programs.is_empty(),
                    "{}: {} has no program",
                    i.id,
                    t.path
                );
                for never in NEVER {
                    assert!(!t.path.contains(never), "{}: {}", i.id, t.path);
                    assert!(
                        !t.masks.iter().any(|m| m.eq_ignore_ascii_case(never)),
                        "{}: {never}",
                        i.id
                    );
                }
                // A profile folder itself is never taken whole.
                if t.path.ends_with('*') || t.path.ends_with("Stable") {
                    assert!(!t.masks.is_empty(), "{}: whole profile {}", i.id, t.path);
                }
            }
        }
        assert_eq!(program_name("CHROME.EXE"), "Google Chrome");
        assert_eq!(program_name("other.exe"), "other.exe");
    }

    /// Windows' own components are its handlers' work, in their group, and
    /// need an administrator's window; nothing else does.
    #[test]
    fn only_windows_own_components_need_an_administrator() {
        let admin: Vec<&str> = catalog()
            .iter()
            .filter(|i| i.admin_only())
            .map(|i| i.id)
            .collect();
        assert_eq!(
            admin,
            [
                "update_cleanup",
                "previous_windows",
                "delivery_optimization",
                "setup_files",
                "defender_files",
                "driver_packages",
                "windows_esd"
            ]
        );
        for i in catalog().iter().filter(|i| i.admin_only()) {
            assert_eq!(i.group, "windows", "{}", i.id);
            assert!(i
                .targets
                .iter()
                .all(|t| matches!(t.base, Base::VolumeCache | Base::ComponentStore)));
            assert!(!i.manual_only() && !i.per_user());
        }
    }

    /// Журналы, которые нашла чужая программа очистки (16.11.2026): берём только
    /// безопасное. Старые поколения журналов WMI уходят, а файл, в который сейчас
    /// пишет сессия, остаётся. Живые журналы баз и сессий в список не попадают.
    #[test]
    fn only_rotated_wmi_logs_and_no_live_journals() {
        let logs = catalog().iter().find(|i| i.id == "windows_logs").unwrap();
        let wmi = logs
            .targets
            .iter()
            .find(|t| t.path == r"System32\LogFiles\WMI")
            .expect("WMI target");
        let hits = |name: &str| {
            wmi.masks
                .iter()
                .any(|m| crate::engine::matches_mask(m, name))
        };
        assert!(hits("NtfsLog.etl.006"));
        assert!(hits("Diagtrack-Listener.etl.001"));
        assert!(!hits("NtfsLog.etl"), "the session's own file is open");
        assert!(!wmi.recursive, "RtBackup below it is live");
        for t in logs.targets {
            for live in [
                "catroot2",
                "DataStore",
                "WebCache",
                "MeasuredBoot",
                "RtBackup",
            ] {
                assert!(!t.path.contains(live), "{} must not be cleaned", t.path);
            }
            assert!(!t.masks.contains(&"setupapi.dev.log"));
        }
    }
}
