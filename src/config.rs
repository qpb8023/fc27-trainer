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
