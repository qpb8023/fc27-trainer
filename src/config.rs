use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub process_name: String,
    pub module_name: String,
    pub gameplay: GameplayCfg,
    pub database: DatabaseCfg,
    pub freeze_timer: FreezeTimerCfg,
    pub stamina: StaminaCfg,
    /// 可选：覆盖默认的 PlayStyles 位定义
    #[serde(default)]
    pub playstyles: Option<Vec<PlaystyleDef>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GameplayCfg {
    pub signature: String,
    pub fallback_offset: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseCfg {
    pub signature: String,
    #[serde(default = "default_db_rip_off")]
    pub rip_offset: usize,
    pub fallback_offset: u64,
    #[serde(default = "default_players_table")]
    pub players_table: String,
    #[serde(default = "default_t1")]
    pub playstyle_field: String,
    #[serde(default = "default_t2")]
    pub playstyle_field2: String,
    #[serde(default = "default_it1")]
    pub playstyle_plus_field: String,
    #[serde(default = "default_it2")]
    pub playstyle_plus_field2: String,
    #[serde(default = "default_pos_fields")]
    pub position_fields: Vec<String>,
}

fn default_db_rip_off() -> usize { 4 }
fn default_players_table() -> String { "players".into() }
fn default_t1() -> String { "trait1".into() }
fn default_t2() -> String { "trait2".into() }
fn default_it1() -> String { "icontrait1".into() }
fn default_it2() -> String { "icontrait2".into() }
fn default_pos_fields() -> Vec<String> {
    (1..=7).map(|i| format!("preferredposition{i}")).collect()
}

#[derive(Debug, Clone, Deserialize)]
pub struct FreezeTimerCfg {
    pub signature: String,
    pub offset: i64,
    pub patch_bytes: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StaminaCfg {
    #[serde(default = "default_team_mode")]
    pub team_mode: String,
    pub player_list_offset: u64,
    pub team_list_stride: u64,
    #[allow(dead_code)]
    pub teams_array_offset: u64,
    #[allow(dead_code)]
    pub team_users_offset: u64,
    pub player_fatigue_off: u64,
    #[allow(dead_code)]
    pub player_clock_off: u64,
    pub long_fatigue_off: u64,
    pub short_fatigue_off: u64,
    pub interval_ms: u64,
}

fn default_team_mode() -> String {
    "auto".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlaystyleDef {
    pub name: String,
    pub category: String,
    pub bit: u32,
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&text)?)
    }

    pub fn playstyle_list(&self) -> Vec<PlaystyleDef> {
        self.playstyles.clone().unwrap_or_else(default_playstyles)
    }
}

/// 从 FC27.exe (0x9E479E8 & 0x1C22E48) 提取的真实 PlayStyles 位序：
///   bit  0..29 -> players.trait1 / players.icontrait1 (低 30 位)
///   bit 30..43 -> players.trait2 / players.icontrait2 (bit - 30)
pub fn default_playstyles() -> Vec<PlaystyleDef> {
    let entries: &[(&str, &str, u32)] = &[
        // 射门 (0..7)
        ("射门", "精准射门 Finesse", 0),
        ("射门", "挑射 Chip Shot", 1),
        ("射门", "大力射门 Power Shot", 2),
        ("射门", "定位球 Dead Ball", 3),
        ("射门", "精准头球 Precision Header", 4),
        ("射门", "杂技 Acrobatic", 5),
        ("射门", "贴地低射 Low Driven", 6),
        ("射门", "拓荒者 Trailblazing", 7),
        // 传球 (8..13)
        ("传球", "精妙直塞 Incisive", 8),
        ("传球", "快速传球 Pinged", 9),
        ("传球", "长传大师 Long Ball", 10),
        ("传球", "Tiki Taka", 11),
        ("传球", "弧线传中 Whipped", 12),
        ("传球", "创意传球 Inventive", 13),
        // 防守 (14..19)
        ("防守", "快速卡位 Jockey", 14),
        ("防守", "铜墙铁壁 Block", 15),
        ("防守", "拦截大师 Intercept", 16),
        ("防守", "预判断球 Anticipate", 17),
        ("防守", "滑铲高手 Slide Tackle", 18),
        ("防守", "防空专家 Aerial Def", 19),
        // 控球 (20..24)
        ("控球", "技术盘带 Technical", 20),
        ("控球", "极速带球 Rapid", 21),
        ("控球", "第一脚触球 First Touch", 22),
        ("控球", "花式诡术 Trickster", 23),
        ("控球", "护球逼抢 Press Proven", 24),
        // 身体 (25..29)
        ("身体", "爆发加速 Quick Step", 25),
        ("身体", "不知疲倦 Relentless", 26),
        ("身体", "大力界外球 Long Throw", 27),
        ("身体", "强硬对抗 Bruiser", 28),
        ("身体", "铁腕压制 Enforcer", 29),
        // 门将 (30..35 -> trait2 bit 0..5)
        ("门将", "手抛远球 GK Long Throw", 30),
        ("门将", "用脚扑救 Footwork", 31),
        ("门将", "出击摘传中 Cross Claimer", 32),
        ("门将", "果断出击 Rush Out", 33),
        ("门将", "超长臂展 Far Reach", 34),
        ("门将", "极限扑救 Deflector", 35),
        // 生涯特质 (38..43 -> trait2 bit 8..13)
        ("生涯", "铁人 Solid Player", 38),
        ("生涯", "团队球员 Team Player", 39),
        ("生涯", "一人一城 One Club", 40),
        ("生涯", "领袖气质 Leadership", 42),
        ("生涯", "超级替补 Super Sub", 43),
    ];
    entries
        .iter()
        .map(|&(cat, name, bit)| PlaystyleDef {
            category: cat.to_string(),
            name: name.to_string(),
            bit,
        })
        .collect()
}

/// FIFA/FC 数据库中的位置 ID
pub const POSITIONS: &[(&str, i32)] = &[
    ("GK", 0),
    ("RWB", 2),
    ("RB", 3),
    ("CB", 5),
    ("LB", 7),
    ("LWB", 8),
    ("CDM", 10),
    ("RM", 12),
    ("CM", 14),
    ("LM", 16),
    ("CAM", 18),
    ("CF", 21),
    ("RW", 23),
    ("ST", 25),
    ("LW", 27),
];

pub fn position_name(id: i32) -> &'static str {
    POSITIONS
        .iter()
        .find(|&&(_, pid)| pid == id)
        .map(|&(name, _)| name)
        .unwrap_or("?")
}

/// CPU 难度等级表 (来自 FC27.exe + 0x9E48A50, 用于 MatchData+0xFF2C)
pub const DIFFICULTY_LEVELS: &[(i32, &str, f32)] = &[
    (0, "初学者", 0.00),
    (1, "业余", 0.10),
    (2, "半职业", 0.25),
    (3, "职业", 0.50),
    (4, "世界级", 0.75),
    (5, "传奇", 1.00),
];

/// players 表中全部 34 项能力字段名 (用于一键 99 全能力直写内存)
pub const ALL_34_PLAYER_ATTRS: &[&str] = &[
    "acceleration",
    "sprintspeed",
    "positioning",
    "finishing",
    "shotpower",
    "longshots",
    "volleys",
    "penalties",
    "vision",
    "crossing",
    "freekickaccuracy",
    "shortpassing",
    "longpassing",
    "curve",
    "agility",
    "balance",
    "reactions",
    "ballcontrol",
    "dribbling",
    "composure",
    "interceptions",
    "headingaccuracy",
    "defensiveawareness",
    "standingtackle",
    "slidingtackle",
    "jumping",
    "stamina",
    "strength",
    "aggression",
    "gkdiving",
    "gkhandling",
    "gkkicking",
    "gkpositioning",
    "gkreflexes",
];

/// 球员来源分类（区分传奇 Icon / 英雄 Hero / 名人堂 HOF / EA 现役）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerOrigin {
    Icon,
    Hero,
    Hof,
    Standard,
}

impl PlayerOrigin {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Icon => "传奇",
            Self::Hero => "英雄",
            Self::Hof => "名人堂",
            Self::Standard => "EA",
        }
    }

    pub fn search_tag(self) -> &'static str {
        match self {
            Self::Icon => "传奇 icon",
            Self::Hero => "英雄 hero",
            Self::Hof => "名人堂 hof",
            Self::Standard => "ea 现役",
        }
    }
}

/// FC27_HOF16 专属 21 名名人堂 (HOF / 邪典球星) 球员 ID（严格升序）
const HOF_PLAYER_IDS: &[u32] = &[
    155885, // Aiden McGeady
    156321, // Adebayo Akinfenwa
    164859, // Theo Walcott
    164994, // Jakub Blaszczykowski
    167905, // Antonio Valencia
    169051, // Fredy Guarin
    169721, // Micah Richards
    170369, // Giovani dos Santos
    170733, // Gervinho
    172049, // Eljero Elia
    176944, // Marouane Fellaini
    178322, // Miguel Layun
    179527, // Loic Remy
    179944, // David Luiz
    180175, // Alexandre Pato
    186627, // Mario Balotelli
    188428, // Seydou Doumbia
    189362, // Hulk
    199835, // Emmanuel Emenike
    203551, // Alessandro Florenzi
    204550, // Victor Ibarbo
];

/// EA SPORTS FC 官方传奇 (Icons) 球员 ID 表（严格升序）
const ICON_PLAYER_IDS: &[u32] = &[
    41,     // Iniesta
    51,     // Alan Shearer
    240,    // Roy Keane
    246,    // Paul Scholes
    250,    // David Beckham
    488,    // Oliver Kahn
    1041,   // Javier Zanetti
    1088,   // Alessandro Nesta
    1114,   // Roberto Baggio
    1116,   // Marcel Desailly
    1179,   // Gianluigi Buffon
    1183,   // Fabio Cannavaro
    1201,   // Gianfranco Zola
    1238,   // Francesco Totti
    1397,   // Zinedine Zidane
    1605,   // Robert Pires
    1615,   // Lilian Thuram
    1620,   // Emmanuel Petit
    1625,   // Thierry Henry
    1668,   // Claude Makelele
    4231,   // Rivaldo
    4833,   // Hristo Stoichkov
    5003,   // Cafu
    5419,   // Michael Owen
    5471,   // Frank Lampard
    5479,   // Casillas
    5589,   // Luis Figo
    6235,   // Pavel Nedved
    7289,   // Rio Ferdinand
    7512,   // Hernan Crespo
    7763,   // Andrea Pirlo
    9676,   // Samuel Eto'o
    10264,  // Ruud van Nistelrooy
    10535,  // Xavi
    13128,  // Andriy Shevchenko
    13743,  // Steven Gerrard
    23174,  // Juan Roman Riquelme
    28130,  // Ronaldinho
    31432,  // Didier Drogba
    34079,  // Ashley Cole
    37576,  // Ronaldo
    41236,  // Zlatan Ibrahimovic
    45197,  // Xabi Alonso
    45661,  // Raul
    45674,  // Michael Essien
    48940,  // Petr Cech
    49369,  // Fernando Torres
    51539,  // Edwin van der Sar
    54050,  // Wayne Rooney
    71557,  // Gareth Bale
    71587,  // Marinette Pichon
    71608,  // Julie Foudy
    77676,  // Steffi Jones
    77790,  // Sissi
    82092,  // Mario Kempes
    82094,  // Geoff Hurst
    120533, // Pepe
    121939, // Philipp Lahm
    121944, // Bastian Schweinsteiger
    138449, // Kaka
    138956, // Giorgio Chiellini
    140601, // Nemanja Vidic
    153079, // Sergio Aguero
    156353, // Luis Hernandez
    156616, // Franck Ribery
    161840, // Fernando Hierro
    162895, // Cesc Fabregas
    166124, // Gheorghe Hagi
    166149, // Hugo Sanchez
    166691, // Zico
    166906, // Franco Baresi
    167135, // Carlos Alberto
    167198, // Eric Cantona
    167680, // Ronald Koeman
    168473, // Franz Beckenbauer
    168542, // David Silva
    176676, // Marcelo
    182521, // Toni Kroos
    190042, // Diego Armando Maradona
    190044, // Bobby Moore
    190045, // Johan Cruyff
    190046, // Socrates
    190048, // Gerd Muller
    191190, // Rivellino
    191208, // Cha Bum Kun
    191695, // Emilio Butragueno
    192181, // Marco van Basten
    192190, // Dunga
    201535, // Raphael Varane
    214098, // Frank Rijkaard
    214100, // Ruud Gullit
    214267, // Gary Lineker
    214649, // Davor Suker
    221162, // Gabriel Batistuta
    221199, // Paolo Rossi
    222000, // Michael Laudrup
    226293, // Nadine Angerer
    226301, // Alex Morgan
    226330, // Tobin Heath
    226359, // Christine Sinclair
    226369, // Lotta Schelin
    226764, // George Best
    226895, // Formiga
    226975, // Caroline Seger
    227002, // Aya Miyama
    227006, // Homare Sawa
    227263, // Kelly Smith
    227324, // Camille Abily
    230025, // Bobby Charlton
    237067, // Pele
    238382, // Alessandro Del Piero
    238384, // Carles Puyol
    238388, // Dennis Bergkamp
    238424, // Patrick Kluivert
    238427, // Patrick Vieira
    238428, // Peter Schmeichel
    238430, // Roberto Carlos
    238435, // Lothar Matthaus
    238439, // Paolo Maldini
    238443, // Laurent Blanc
    239261, // Henrik Larsson
    242510, // Miroslav Klose
    242519, // Eusebio
    243027, // Juan Sebastian Veron
    243029, // Sol Campbell
    243030, // Gennaro Gattuso
    243075, // Karl-Heinz Rummenigge
    247515, // John Barnes
    247553, // Garrincha
    247699, // Kenny Dalglish
    247703, // Ian Rush
    248146, // Ian Wright
    250890, // Gianluca Zambrotta
    254642, // Ferenc Puskas
    262112, // Robin van Persie
    268513, // Jairzinho
    275243, // Mia Hamm
    275276, // Birgit Prinz
];

/// EA SPORTS FC 官方英雄 (Heroes) 球员 ID 表（严格升序）
const HERO_PLAYER_IDS: &[u32] = &[
    27,     // Joe Cole
    330,    // Robbie Keane
    570,    // Jay-Jay Okocha
    1025,   // Rui Costa
    1551,   // Ludovic Giuly
    1845,   // Ole Gunnar Solskjaer
    3622,   // Ricardo Carvalho
    5454,   // Bixente Lizarazu
    5467,   // Jamie Carragher
    5661,   // Fernando Morientes
    5673,   // Jari Litmanen
    5679,   // Nwankwo Kanu
    5739,   // Tugay Kerimoglu
    5740,   // Jaap Stam
    6975,   // Freddie Ljungberg
    7743,   // Landon Donovan
    8348,   // Michel Salgado
    8473,   // Tomas Rosicky
    10704,  // Roy Makaay
    10959,  // Pablo Aimar
    15723,  // Dirk Kuyt
    16254,  // Tim Howard
    16619,  // Ivan Cordoba
    19977,  // Sami Hyypia
    20289,  // Yaya Toure
    20775,  // Quaresma
    21146,  // Michael Carrick
    25420,  // Claudio Pizarro
    25924,  // Capdevila
    26709,  // Rafael Marquez
    28765,  // Ze Roberto
    30110,  // Dimitar Berbatov
    39386,  // DaMarcus Beasley
    44897,  // Jerzy Dudek
    45574,  // Rafael Van der Vaart
    46857,  // Morten Gamst Pedersen
    47390,  // Gilberto Silva
    50542,  // Jermain Defoe
    50752,  // Ledley King
    51257,  // Peter Crouch
    51412,  // Tim Cahill
    53302,  // Daniele De Rossi
    77787,  // Ivan Zamorano
    81644,  // Uli Hoeness
    84415,  // Hege Riise
    119152, // Kolo Toure
    120274, // Antonio Di Natale
    135455, // Maicon
    137186, // Andrea Barzagli
    138123, // Esteban Cambiasso
    142754, // Javier Mascherano
    150418, // Mario Gomez
    155897, // Clint Dempsey
    163631, // Leighton Baines
    165239, // Samir Nasri
    166676, // Rudi Voller
    167134, // Jean-Pierre Papin
    167425, // Abedi Pele
    168886, // Sami Al Jaber
    170890, // Blaise Matuidi
    171833, // Daniel Sturridge
    171877, // Marek Hamsik
    173210, // Claudio Marchisio
    181783, // Mario Mandzukic
    183277, // Eden Hazard
    184943, // Ramires
    191694, // Jorge Campos
    191972, // David Ginola
    214101, // Paulo Futre
    215732, // Oliver Bierhoff
    224458, // Diogo Jota
    226306, // Celia Sasic
    226307, // Simone Laudehr
    226362, // Louisa Necib
    226373, // Nadine Kessler
    227261, // Alex Scott
    227262, // Jill Scott
    227270, // Ellen White
    227271, // Fara Williams
    227315, // Laura Georges
    233700, // Gianluca Vialli
    242625, // Hidetoshi Nakata
    251483, // Vincent Kompany
    261593, // Jurgen Kohler
    262271, // Diego Milito
    262285, // Guti
    266473, // Park Ji Sung
    266690, // Lucio
    266691, // Diego Forlan
    266694, // Saeed Al Owairan
    266801, // Harry Kewell
    267275, // Yuki Nagasato
    273812, // Steve McManaman
    274750, // Wesley Sneijder
    274966, // Carlos Tevez
    274967, // John Arne Riise
    275049, // Enzo Francescoli
    275092, // Sonia Bompastor
];

pub fn classify_player_origin(pid: u32, in_edited: bool, overall: i32) -> PlayerOrigin {
    if HOF_PLAYER_IDS.binary_search(&pid).is_ok() {
        return PlayerOrigin::Hof;
    }
    if ICON_PLAYER_IDS.binary_search(&pid).is_ok() {
        return PlayerOrigin::Icon;
    }
    if HERO_PLAYER_IDS.binary_search(&pid).is_ok() {
        return PlayerOrigin::Hero;
    }
    // 兼容其他第三方传奇/英雄阵容补丁（editedplayernames 中的非青训自定义传奇/英雄）
    if in_edited && pid < 400_000 {
        if overall >= 88 {
            return PlayerOrigin::Icon;
        }
        return PlayerOrigin::Hero;
    }
    PlayerOrigin::Standard
}
