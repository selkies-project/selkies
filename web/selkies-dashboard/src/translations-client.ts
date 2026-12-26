/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The strings the client interface has beyond the dashboard's, one dictionary
 * per locale by the keys of `translations`. The page adds them where that
 * interface is mounted, and `locales.ts` writes both tables out for the native
 * program.
 * @module
 */
import type { Dictionary } from "./translations.ts";

export const clientTranslations: Record<string, Dictionary> = {
    en: {
        audio: {
            mute: "Mute",
            volume: "Volume",
        },
        category: {
            collaboration: "Collaboration",
            input: "Input",
            workspace: "Workspace",
        },
        control: {
            filePortal: "File Portal",
            pointerLock: "Pointer Lock",
            touchGamepadProfile: "Touch Gamepad",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Fullscreen",
            seamless: "Seamless Mode",
            windowed: "Windowed",
        },
        grants: {
            gamepad: "Gamepad Grant",
            input: "Input Grant",
            title: "Viewer Grants",
        },
        hub: {
            connect: "Connect",
            directHosts: "Direct Hosts",
            disconnect: "Disconnect",
            pairConnect: "Pair / Connect",
            runningSessions: "Running Sessions",
            sealskinApps: "SealSkin Apps",
            title: "Session Hub",
        },
        osd: {
            title: "Perf OSD",
        },
        palette: {
            placeholder: "Filter controls...",
            title: "Command Palette",
        },
        presets: {
            apply: "Apply Preset",
            title: "Presets",
        },
        recording: {
            start: "Start Recording",
            stop: "Stop Recording",
            title: "Recording",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "UI Shell",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Translucency",
        },
        transport: {
            title: "Transport",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
        client: {
            session: "Session",
            setByServer: "Set by the server",
            stillPicture: "Still picture",
            microphone: "Mic",
            gamepad: "Pad",
            touch: "Touch",
            keyboardAndPointer: "Keyboard and pointer",
            grabShortcut: "Release the keyboard with",
            appearance: "Appearance",
            solid: "Solid",
            light: "Light",
            medium: "Medium",
            strong: "Strong",
            darkTheme: "Dark theme",
            hideHandle: "Hide the handle at rest",
            off: "Off",
            network: "Network",
            graphics: "Graphics",
            moreFigures: "Over the stream",
            search: "Search",
            connected: "Connected",
            connecting: "Connecting",
            disconnected: "Disconnected",
            streams: "Streams",
            overview: "Overview",
            tune: "All settings",
            quick: "Quick settings",
            move: "Move",
            select: "Select",
            previousView: "Previous",
            nextView: "Next",
            refresh: "Refresh",
            failed: "Failed",
            all: "All",
            category: "Category",
            installed: "Installed",
            appsOff: "The server lets no commands run, so apps cannot be installed or started.",
            nothingFound: "Nothing found.",
            remove: "Remove",
            update: "Update",
            launch: "Open",
            install: "Install",
            hosts: "Hosts",
            sessions: "Sessions",
            add: "Add",
            resume: "Resume",
            minimize: "Minimize",
            maximize: "Maximize",
            noHosts: "No hosts yet. Add one by its address.",
            noWorkspace: "No workspace yet. Add one with its pairing code.",
            noSessions: "No sessions are running.",
            pinned: "Pinned",
            edit: "Edit",
            address: "Address",
            user: "User name",
            password: "Password",
            save: "Save",
            saveHost: "Save without connecting",
            host: "Host",
            workspace: "Workspace",
            pairSays: "Paste the pairing code or link of a SealSkin workspace, or a link to a host.",
            pairCode: "Pairing code",
            pair: "Pair",
            badAddress: "That is not an address of a host.",
        },
    },
    es: {
        audio: {
            mute: "Silenciar",
            volume: "Volumen",
        },
        category: {
            collaboration: "Colaboración",
            input: "Entrada",
            workspace: "Espacio",
        },
        control: {
            filePortal: "Portal de archivos",
            pointerLock: "Bloqueo de puntero",
            touchGamepadProfile: "Mando táctil",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Pantalla completa",
            seamless: "Modo integrado",
            windowed: "Ventana",
        },
        grants: {
            gamepad: "Permiso de mando",
            input: "Permiso de entrada",
            title: "Permisos de visor",
        },
        hub: {
            connect: "Conectar",
            directHosts: "Equipos directos",
            disconnect: "Desconectar",
            pairConnect: "Vincular / Conectar",
            runningSessions: "Sesiones activas",
            sealskinApps: "Apps SealSkin",
            title: "Centro de sesiones",
        },
        osd: {
            title: "OSD de rendimiento",
        },
        palette: {
            placeholder: "Filtrar controles...",
            title: "Paleta de comandos",
        },
        presets: {
            apply: "Aplicar ajuste",
            title: "Preajustes",
        },
        recording: {
            start: "Iniciar grabación",
            stop: "Detener grabación",
            title: "Grabación",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "Interfaz",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Translucidez",
        },
        transport: {
            title: "Transporte",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    zh_cn: {
        audio: {
            mute: "静音",
            volume: "音量",
        },
        category: {
            collaboration: "协作",
            input: "输入",
            workspace: "工作区",
        },
        control: {
            filePortal: "文件入口",
            pointerLock: "指针锁定",
            touchGamepadProfile: "触控手柄",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "全屏",
            seamless: "无缝模式",
            windowed: "窗口",
        },
        grants: {
            gamepad: "手柄权限",
            input: "输入权限",
            title: "观看者权限",
        },
        hub: {
            connect: "连接",
            directHosts: "直连主机",
            disconnect: "断开连接",
            pairConnect: "配对 / 连接",
            runningSessions: "运行中会话",
            sealskinApps: "SealSkin 应用",
            title: "会话中心",
        },
        osd: {
            title: "性能浮窗",
        },
        palette: {
            placeholder: "筛选控制项...",
            title: "命令面板",
        },
        presets: {
            apply: "应用预设",
            title: "预设",
        },
        recording: {
            start: "开始录制",
            stop: "停止录制",
            title: "录制",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "界面外壳",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "透明度",
        },
        transport: {
            title: "传输协议",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    zh_tw: {
        audio: {
            mute: "靜音",
            volume: "音量",
        },
        category: {
            collaboration: "協作",
            input: "輸入",
            workspace: "工作區",
        },
        control: {
            filePortal: "檔案入口",
            pointerLock: "指標鎖定",
            touchGamepadProfile: "觸控手把",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "全螢幕",
            seamless: "無縫模式",
            windowed: "視窗",
        },
        grants: {
            gamepad: "手把權限",
            input: "輸入權限",
            title: "觀看者權限",
        },
        hub: {
            connect: "連線",
            directHosts: "直連主機",
            disconnect: "中斷連線",
            pairConnect: "配對 / 連線",
            runningSessions: "執行中工作階段",
            sealskinApps: "SealSkin 應用程式",
            title: "工作階段中心",
        },
        osd: {
            title: "效能浮窗",
        },
        palette: {
            placeholder: "篩選控制項...",
            title: "命令面板",
        },
        presets: {
            apply: "套用預設",
            title: "預設",
        },
        recording: {
            start: "開始錄製",
            stop: "停止錄製",
            title: "錄製",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "介面外殼",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "透明度",
        },
        transport: {
            title: "傳輸協定",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    hi: {
        audio: {
            mute: "म्यूट",
            volume: "वॉल्यूम",
        },
        category: {
            collaboration: "सहयोग",
            input: "इनपुट",
            workspace: "कार्यक्षेत्र",
        },
        control: {
            filePortal: "फ़ाइल पोर्टल",
            pointerLock: "पॉइंटर लॉक",
            touchGamepadProfile: "टच गेमपैड",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "पूर्ण स्क्रीन",
            seamless: "सीमलेस मोड",
            windowed: "विंडो",
        },
        grants: {
            gamepad: "गेमपैड अनुमति",
            input: "इनपुट अनुमति",
            title: "दर्शक अनुमतियाँ",
        },
        hub: {
            connect: "कनेक्ट करें",
            directHosts: "सीधे होस्ट",
            disconnect: "डिस्कनेक्ट",
            pairConnect: "पेयर / कनेक्ट",
            runningSessions: "सक्रिय सत्र",
            sealskinApps: "SealSkin ऐप्स",
            title: "सत्र हब",
        },
        osd: {
            title: "प्रदर्शन OSD",
        },
        palette: {
            placeholder: "नियंत्रण फ़िल्टर करें...",
            title: "कमांड पैलेट",
        },
        presets: {
            apply: "प्रीसेट लागू करें",
            title: "प्रीसेट",
        },
        recording: {
            start: "रिकॉर्डिंग शुरू करें",
            stop: "रिकॉर्डिंग रोकें",
            title: "रिकॉर्डिंग",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "UI शेल",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "पारदर्शिता",
        },
        transport: {
            title: "ट्रांसपोर्ट",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    pt: {
        audio: {
            mute: "Mudo",
            volume: "Volume",
        },
        category: {
            collaboration: "Colaboração",
            input: "Entrada",
            workspace: "Espaço",
        },
        control: {
            filePortal: "Portal de arquivos",
            pointerLock: "Bloqueio do ponteiro",
            touchGamepadProfile: "Controle tátil",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Tela cheia",
            seamless: "Modo integrado",
            windowed: "Janela",
        },
        grants: {
            gamepad: "Permissão de controle",
            input: "Permissão de entrada",
            title: "Permissões de visor",
        },
        hub: {
            connect: "Conectar",
            directHosts: "Hosts diretos",
            disconnect: "Desconectar",
            pairConnect: "Parear / Conectar",
            runningSessions: "Sessões ativas",
            sealskinApps: "Apps SealSkin",
            title: "Central de sessões",
        },
        osd: {
            title: "OSD de desempenho",
        },
        palette: {
            placeholder: "Filtrar controles...",
            title: "Paleta de comandos",
        },
        presets: {
            apply: "Aplicar predefinição",
            title: "Predefinições",
        },
        recording: {
            start: "Iniciar gravação",
            stop: "Parar gravação",
            title: "Gravação",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "Shell UI",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Translucidez",
        },
        transport: {
            title: "Transporte",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    fr: {
        audio: {
            mute: "Muet",
            volume: "Volume",
        },
        category: {
            collaboration: "Collaboration",
            input: "Entrée",
            workspace: "Espace",
        },
        control: {
            filePortal: "Portail de fichiers",
            pointerLock: "Verrouillage pointeur",
            touchGamepadProfile: "Manette tactile",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Plein écran",
            seamless: "Mode intégré",
            windowed: "Fenêtré",
        },
        grants: {
            gamepad: "Accès manette",
            input: "Accès saisie",
            title: "Accès spectateurs",
        },
        hub: {
            connect: "Connecter",
            directHosts: "Hôtes directs",
            disconnect: "Déconnecter",
            pairConnect: "Associer / Connecter",
            runningSessions: "Sessions actives",
            sealskinApps: "Apps SealSkin",
            title: "Hub de sessions",
        },
        osd: {
            title: "OSD performances",
        },
        palette: {
            placeholder: "Filtrer les contrôles...",
            title: "Palette de commandes",
        },
        presets: {
            apply: "Appliquer le préréglage",
            title: "Préréglages",
        },
        recording: {
            start: "Démarrer l'enregistrement",
            stop: "Arrêter l'enregistrement",
            title: "Enregistrement",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "Interface",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Translucidité",
        },
        transport: {
            title: "Transport",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    ru: {
        audio: {
            mute: "Без звука",
            volume: "Громкость",
        },
        category: {
            collaboration: "Совместная работа",
            input: "Ввод",
            workspace: "Рабочая область",
        },
        control: {
            filePortal: "Файловый портал",
            pointerLock: "Захват курсора",
            touchGamepadProfile: "Сенсорный геймпад",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Полный экран",
            seamless: "Бесшовный режим",
            windowed: "В окне",
        },
        grants: {
            gamepad: "Доступ к геймпаду",
            input: "Доступ к вводу",
            title: "Права зрителей",
        },
        hub: {
            connect: "Подключить",
            directHosts: "Прямые узлы",
            disconnect: "Отключить",
            pairConnect: "Связать / Подключить",
            runningSessions: "Активные сессии",
            sealskinApps: "Приложения SealSkin",
            title: "Центр сессий",
        },
        osd: {
            title: "Оверлей метрик",
        },
        palette: {
            placeholder: "Фильтр элементов...",
            title: "Палитра команд",
        },
        presets: {
            apply: "Применить пресет",
            title: "Пресеты",
        },
        recording: {
            start: "Начать запись",
            stop: "Остановить запись",
            title: "Запись",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "Оболочка UI",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Прозрачность",
        },
        transport: {
            title: "Транспорт",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    de: {
        audio: {
            mute: "Stumm",
            volume: "Lautstärke",
        },
        category: {
            collaboration: "Zusammenarbeit",
            input: "Eingabe",
            workspace: "Arbeitsbereich",
        },
        control: {
            filePortal: "Dateiportal",
            pointerLock: "Zeigersperre",
            touchGamepadProfile: "Touch-Gamepad",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Vollbild",
            seamless: "Nahtlos-Modus",
            windowed: "Fenster",
        },
        grants: {
            gamepad: "Gamepad-Freigabe",
            input: "Eingabefreigabe",
            title: "Zuschauerrechte",
        },
        hub: {
            connect: "Verbinden",
            directHosts: "Direkte Hosts",
            disconnect: "Trennen",
            pairConnect: "Koppeln / Verbinden",
            runningSessions: "Aktive Sitzungen",
            sealskinApps: "SealSkin-Apps",
            title: "Sitzungs-Hub",
        },
        osd: {
            title: "Leistungs-OSD",
        },
        palette: {
            placeholder: "Steuerelemente filtern...",
            title: "Befehlspalette",
        },
        presets: {
            apply: "Vorlage anwenden",
            title: "Vorlagen",
        },
        recording: {
            start: "Aufnahme starten",
            stop: "Aufnahme stoppen",
            title: "Aufnahme",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "UI-Shell",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Transparenz",
        },
        transport: {
            title: "Transport",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    tr: {
        audio: {
            mute: "Sessiz",
            volume: "Ses",
        },
        category: {
            collaboration: "İş birliği",
            input: "Giriş",
            workspace: "Çalışma alanı",
        },
        control: {
            filePortal: "Dosya Portalı",
            pointerLock: "İmleç Kilidi",
            touchGamepadProfile: "Dokunmatik Oyun Kolu",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Tam ekran",
            seamless: "Kesintisiz Mod",
            windowed: "Pencere",
        },
        grants: {
            gamepad: "Oyun Kolu İzni",
            input: "Giriş İzni",
            title: "İzleyici İzinleri",
        },
        hub: {
            connect: "Bağlan",
            directHosts: "Doğrudan Sunucular",
            disconnect: "Bağlantıyı kes",
            pairConnect: "Eşleştir / Bağlan",
            runningSessions: "Aktif Oturumlar",
            sealskinApps: "SealSkin Uygulamaları",
            title: "Oturum Merkezi",
        },
        osd: {
            title: "Performans OSD",
        },
        palette: {
            placeholder: "Denetimleri filtrele...",
            title: "Komut Paleti",
        },
        presets: {
            apply: "Ön ayarı uygula",
            title: "Ön ayarlar",
        },
        recording: {
            start: "Kaydı başlat",
            stop: "Kaydı durdur",
            title: "Kayıt",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "Arayüz",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Yarı saydamlık",
        },
        transport: {
            title: "Aktarım",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    it: {
        audio: {
            mute: "Muto",
            volume: "Volume",
        },
        category: {
            collaboration: "Collaborazione",
            input: "Input",
            workspace: "Area di lavoro",
        },
        control: {
            filePortal: "Portale file",
            pointerLock: "Blocco puntatore",
            touchGamepadProfile: "Gamepad touch",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Schermo intero",
            seamless: "Modalità integrata",
            windowed: "Finestra",
        },
        grants: {
            gamepad: "Permesso gamepad",
            input: "Permesso input",
            title: "Permessi spettatori",
        },
        hub: {
            connect: "Connetti",
            directHosts: "Host diretti",
            disconnect: "Disconnetti",
            pairConnect: "Associa / Connetti",
            runningSessions: "Sessioni attive",
            sealskinApps: "App SealSkin",
            title: "Hub sessioni",
        },
        osd: {
            title: "OSD prestazioni",
        },
        palette: {
            placeholder: "Filtra controlli...",
            title: "Riquadro comandi",
        },
        presets: {
            apply: "Applica preset",
            title: "Preset",
        },
        recording: {
            start: "Avvia registrazione",
            stop: "Ferma registrazione",
            title: "Registrazione",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "Interfaccia",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Trasparenza",
        },
        transport: {
            title: "Trasporto",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    nl: {
        audio: {
            mute: "Dempen",
            volume: "Volume",
        },
        category: {
            collaboration: "Samenwerking",
            input: "Invoer",
            workspace: "Werkruimte",
        },
        control: {
            filePortal: "Bestandsportaal",
            pointerLock: "Aanwijzervergrendeling",
            touchGamepadProfile: "Touch-gamepad",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Volledig scherm",
            seamless: "Naadloze modus",
            windowed: "Venster",
        },
        grants: {
            gamepad: "Gamepadtoegang",
            input: "Invoertoegang",
            title: "Kijkrechten",
        },
        hub: {
            connect: "Verbinden",
            directHosts: "Directe hosts",
            disconnect: "Verbreken",
            pairConnect: "Koppelen / Verbinden",
            runningSessions: "Actieve sessies",
            sealskinApps: "SealSkin-apps",
            title: "Sessiehub",
        },
        osd: {
            title: "Prestatie-OSD",
        },
        palette: {
            placeholder: "Bediening filteren...",
            title: "Opdrachtpalet",
        },
        presets: {
            apply: "Voorinstelling toepassen",
            title: "Voorinstellingen",
        },
        recording: {
            start: "Opname starten",
            stop: "Opname stoppen",
            title: "Opname",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "UI-shell",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Transparantie",
        },
        transport: {
            title: "Transport",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    ar: {
        audio: {
            mute: "كتم",
            volume: "الصوت",
        },
        category: {
            collaboration: "التعاون",
            input: "الإدخال",
            workspace: "مساحة العمل",
        },
        control: {
            filePortal: "بوابة الملفات",
            pointerLock: "قفل المؤشر",
            touchGamepadProfile: "وحدة تحكم لمسية",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "ملء الشاشة",
            seamless: "الوضع السلس",
            windowed: "نافذة",
        },
        grants: {
            gamepad: "إذن وحدة التحكم",
            input: "إذن الإدخال",
            title: "صلاحيات المشاهدين",
        },
        hub: {
            connect: "اتصال",
            directHosts: "المضيفون المباشرون",
            disconnect: "قطع الاتصال",
            pairConnect: "إقران / اتصال",
            runningSessions: "الجلسات النشطة",
            sealskinApps: "تطبيقات SealSkin",
            title: "مركز الجلسات",
        },
        osd: {
            title: "شاشة الأداء",
        },
        palette: {
            placeholder: "تصفية عناصر التحكم...",
            title: "لوحة الأوامر",
        },
        presets: {
            apply: "تطبيق الإعداد",
            title: "الإعدادات المسبقة",
        },
        recording: {
            start: "بدء التسجيل",
            stop: "إيقاف التسجيل",
            title: "التسجيل",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "واجهة الاستخدام",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "الشفافية",
        },
        transport: {
            title: "النقل",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    ko: {
        audio: {
            mute: "음소거",
            volume: "볼륨",
        },
        category: {
            collaboration: "협업",
            input: "입력",
            workspace: "작업 공간",
        },
        control: {
            filePortal: "파일 포털",
            pointerLock: "포인터 잠금",
            touchGamepadProfile: "터치 게임패드",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "전체 화면",
            seamless: "심리스 모드",
            windowed: "창 모드",
        },
        grants: {
            gamepad: "게임패드 권한",
            input: "입력 권한",
            title: "시청자 권한",
        },
        hub: {
            connect: "연결",
            directHosts: "직접 호스트",
            disconnect: "연결 해제",
            pairConnect: "페어링 / 연결",
            runningSessions: "실행 중인 세션",
            sealskinApps: "SealSkin 앱",
            title: "세션 허브",
        },
        osd: {
            title: "성능 OSD",
        },
        palette: {
            placeholder: "컨트롤 필터...",
            title: "명령 팔레트",
        },
        presets: {
            apply: "프리셋 적용",
            title: "프리셋",
        },
        recording: {
            start: "녹화 시작",
            stop: "녹화 중지",
            title: "녹화",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "UI 셸",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "반투명도",
        },
        transport: {
            title: "전송",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    ja: {
        audio: {
            mute: "ミュート",
            volume: "音量",
        },
        category: {
            collaboration: "共同作業",
            input: "入力",
            workspace: "ワークスペース",
        },
        control: {
            filePortal: "ファイルポータル",
            pointerLock: "ポインターロック",
            touchGamepadProfile: "タッチゲームパッド",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "全画面",
            seamless: "シームレスモード",
            windowed: "ウィンドウ",
        },
        grants: {
            gamepad: "ゲームパッド許可",
            input: "入力許可",
            title: "視聴者権限",
        },
        hub: {
            connect: "接続",
            directHosts: "直接ホスト",
            disconnect: "切断",
            pairConnect: "ペアリング / 接続",
            runningSessions: "実行中のセッション",
            sealskinApps: "SealSkin アプリ",
            title: "セッションハブ",
        },
        osd: {
            title: "パフォーマンスOSD",
        },
        palette: {
            placeholder: "コントロールを検索...",
            title: "コマンドパレット",
        },
        presets: {
            apply: "プリセット適用",
            title: "プリセット",
        },
        recording: {
            start: "録画開始",
            stop: "録画停止",
            title: "録画",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "UIシェル",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "透過度",
        },
        transport: {
            title: "トランスポート",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    vi: {
        audio: {
            mute: "Tắt tiếng",
            volume: "Âm lượng",
        },
        category: {
            collaboration: "Cộng tác",
            input: "Đầu vào",
            workspace: "Không gian làm việc",
        },
        control: {
            filePortal: "Cổng tệp",
            pointerLock: "Khóa con trỏ",
            touchGamepadProfile: "Tay cầm cảm ứng",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Toàn màn hình",
            seamless: "Chế độ liền mạch",
            windowed: "Cửa sổ",
        },
        grants: {
            gamepad: "Quyền tay cầm",
            input: "Quyền nhập liệu",
            title: "Quyền người xem",
        },
        hub: {
            connect: "Kết nối",
            directHosts: "Máy chủ trực tiếp",
            disconnect: "Ngắt kết nối",
            pairConnect: "Ghép nối / Kết nối",
            runningSessions: "Phiên đang chạy",
            sealskinApps: "Ứng dụng SealSkin",
            title: "Trung tâm phiên",
        },
        osd: {
            title: "OSD hiệu năng",
        },
        palette: {
            placeholder: "Lọc điều khiển...",
            title: "Bảng lệnh",
        },
        presets: {
            apply: "Áp dụng cài sẵn",
            title: "Cài sẵn",
        },
        recording: {
            start: "Bắt đầu ghi",
            stop: "Dừng ghi",
            title: "Ghi hình",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "Giao diện",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Độ trong mờ",
        },
        transport: {
            title: "Truyền tải",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    th: {
        audio: {
            mute: "ปิดเสียง",
            volume: "ระดับเสียง",
        },
        category: {
            collaboration: "การทำงานร่วมกัน",
            input: "อินพุต",
            workspace: "พื้นที่ทำงาน",
        },
        control: {
            filePortal: "พอร์ทัลไฟล์",
            pointerLock: "ล็อกเคอร์เซอร์",
            touchGamepadProfile: "จอยสัมผัส",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "เต็มหน้าจอ",
            seamless: "โหมดไร้รอยต่อ",
            windowed: "หน้าต่าง",
        },
        grants: {
            gamepad: "สิทธิ์จอยเกม",
            input: "สิทธิ์อินพุต",
            title: "สิทธิ์ผู้ชม",
        },
        hub: {
            connect: "เชื่อมต่อ",
            directHosts: "โฮสต์โดยตรง",
            disconnect: "ตัดการเชื่อมต่อ",
            pairConnect: "จับคู่ / เชื่อมต่อ",
            runningSessions: "เซสชันที่ทำงานอยู่",
            sealskinApps: "แอป SealSkin",
            title: "ศูนย์รวมเซสชัน",
        },
        osd: {
            title: "OSD ประสิทธิภาพ",
        },
        palette: {
            placeholder: "กรองการควบคุม...",
            title: "จานคำสั่ง",
        },
        presets: {
            apply: "ใช้พรีเซ็ต",
            title: "พรีเซ็ต",
        },
        recording: {
            start: "เริ่มบันทึก",
            stop: "หยุดบันทึก",
            title: "การบันทึก",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "เชลล์ UI",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "ความโปร่งแสง",
        },
        transport: {
            title: "การส่งข้อมูล",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    fil: {
        audio: {
            mute: "I-mute",
            volume: "Lakas ng tunog",
        },
        category: {
            collaboration: "Pakikipagtulungan",
            input: "Input",
            workspace: "Workspace",
        },
        control: {
            filePortal: "File Portal",
            pointerLock: "Pointer Lock",
            touchGamepadProfile: "Touch Gamepad",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Buong screen",
            seamless: "Seamless Mode",
            windowed: "May window",
        },
        grants: {
            gamepad: "Pahintulot sa Gamepad",
            input: "Pahintulot sa Input",
            title: "Mga Pahintulot",
        },
        hub: {
            connect: "Ikonekta",
            directHosts: "Direktang Host",
            disconnect: "Idiskonekta",
            pairConnect: "Ipares / Ikonekta",
            runningSessions: "Mga Aktibong Sesyon",
            sealskinApps: "Mga SealSkin App",
            title: "Session Hub",
        },
        osd: {
            title: "Perf OSD",
        },
        palette: {
            placeholder: "Salain ang mga kontrol...",
            title: "Command Palette",
        },
        presets: {
            apply: "Ilapat ang Preset",
            title: "Mga Preset",
        },
        recording: {
            start: "Simulan ang Pag-record",
            stop: "Ihinto ang Pag-record",
            title: "Pag-record",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "UI Shell",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Translucency",
        },
        transport: {
            title: "Transport",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
    da: {
        audio: {
            mute: "Lydløs",
            volume: "Lydstyrke",
        },
        category: {
            collaboration: "Samarbejde",
            input: "Input",
            workspace: "Arbejdsområde",
        },
        control: {
            filePortal: "Filportal",
            pointerLock: "Markørlås",
            touchGamepadProfile: "Touch-gamepad",
            vmCtrlAltDel: "Ctrl+Alt+Del",
        },
        display: {
            fullscreen: "Fuld skærm",
            seamless: "Sømløs tilstand",
            windowed: "Vindue",
        },
        grants: {
            gamepad: "Gamepad-tilladelse",
            input: "Inputtilladelse",
            title: "Seerrettigheder",
        },
        hub: {
            connect: "Forbind",
            directHosts: "Direkte værter",
            disconnect: "Afbryd",
            pairConnect: "Par / Forbind",
            runningSessions: "Aktive sessioner",
            sealskinApps: "SealSkin-apps",
            title: "Sessionshub",
        },
        osd: {
            title: "Ydelses-OSD",
        },
        palette: {
            placeholder: "Filtrer styring...",
            title: "Kommandopalet",
        },
        presets: {
            apply: "Anvend forudindstilling",
            title: "Forudindstillinger",
        },
        recording: {
            start: "Start optagelse",
            stop: "Stop optagelse",
            title: "Optagelse",
        },
        shell: {
            aura: "Aura",
            pulse: "Pulse",
            tactile: "Tactile",
            title: "UI-skal",
            vector01: "VECTOR-01",
        },
        theme: {
            translucency: "Gennemsigtighed",
        },
        transport: {
            title: "Transport",
            webrtc: "WebRTC",
            websockets: "WebSockets",
        },
    },
};
