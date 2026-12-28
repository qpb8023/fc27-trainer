//! 修改器核心引擎 (全部基于 FC27.exe v27.0.9383086 静态逆向验证)
//! - 冻结 / 解冻比赛时间 (MatchClock::Update 补丁)
//! - 比赛时间流速倍率 (MatchClock+0x70)
//! - 自定义跳转到任意比赛分钟 (MatchClock+0x24/+0x28/+0x4C)
//! - 一键结束当前半场 (MatchRules+0x16C4 = 0x10)
//! - 实时比分读写 (MatchRules+0xBD8 -> +0xF68 -> +0x38FE0 -> +team*0x238F8+0x22D74)
//! - 我方无限体力 / 对手全员零体力 / 全局疲劳消耗倍率 (MatchRules+0x2D28/+0x2D2C)
//! - 黑哨特权（单边偏哨）：我方犯规不吃牌 / 我方犯规彻底不吹哨 / 对面禁区内一碰就点球
//! - 比赛内我方全员 99 全属性 / 5★ 花式 / 实时 PlayStyles+ (PlayerFatigue+0x18 -> 0x488 球员数据块)
//! - 比赛内全局属性加成 (MatchRules+0x2CA0, 34 项属性)
//! - 全局快捷键 F1~F5 (Win32 GetAsyncKeyState + 提示音)

use crate::config::{Config, StaminaCfg, DIFFICULTY_LEVELS};
use crate::process::GameProcess;
use crate::tdb::{
    read_live_player_morale, read_live_squad_morale, read_live_squad_role,
    set_live_career_max_squad_size, set_live_coach_slots, set_live_morale_pillar,
    set_live_squad_form_max, set_live_squad_role_and_playtime, squad_role_name,
    upgrade_live_coach_market_5star, CareerBatchWrite, DirectPlayerWrite, MoralePillar,
    PlayerCatalog, PlayerFieldSnapshot, PlayerMoraleSnapshot, SquadMoraleSummary,
    ALL_MORALE_PILLARS,
};
use anyhow::{anyhow, bail, Result};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct MatchInfo {
    pub in_match: bool,
    pub half: u32,
    pub display_seconds: f32,
    pub clock_speed: f32,
    pub home_score: i32,
    pub away_score: i32,
    pub human_teams: Vec<u32>,
    pub our_players: usize,
    pub opp_players: usize,
}

impl MatchInfo {
    pub fn format_summary(&self) -> String {
        if !self.in_match {
            return "未在比赛中 (等待开球)".into();
        }
        let mins = (self.display_seconds / 60.0).floor() as u32;
        let secs = (self.display_seconds % 60.0).floor() as u32;
        let half_name = match self.half {
            0 => "上半场",
            1 => "下半场",
            2 => "加时上",
            3 => "加时下",
            4 => "点球",
            _ => "比赛中",
        };
        let team_desc = match self.human_teams.as_slice() {
            [0] => "我方=主队",
            [1] => "我方=客队",
            [0, 1] => "双方人类",
            _ => "未识别我方",
        };
        format!(
            "{half_name} {mins:02}:{secs:02} ({:.2}x) | 比分 {}:{} | {team_desc} (我方{}人 / 对手{}人)",
            self.clock_speed, self.home_score, self.away_score, self.our_players, self.opp_players
        )
    }
}

struct TimerPatch {
    addr: usize,
    original: Vec<u8>,
}

struct TransferUnlockState {
    cave_addr: usize,
    patches: Vec<(usize, Vec<u8>)>,
}

pub struct Trainer {
    pub cfg: Config,
    pub proc: Option<Arc<GameProcess>>,
    pub gameplay_ptr_addr: usize,
    timer_patch: Option<TimerPatch>,
    // CheckerGoalScored (0x22955BA) 进球封锁 Hook: (hook_addr, cave_addr)
    goal_hook: Option<(usize, usize)>,
    // Bus_1bb9090 (0x1BB9090) 替补席/换人窗口 Hook: (hook_addr, cave_addr)
    bus_hook: Option<(usize, usize)>,
    // 生涯模式去除转会/签约限制 Hook 备份 (可一键完全还原)
    transfer_unlock: Option<TransferUnlockState>,
    // 生涯模式扩充球队人数上限 (52 -> 200) + GetTeamPlayerAt 越界保护 Hook
    squad_cap_state: Option<TransferUnlockState>,
    // 生涯模式雇佣教练不限数量 Hook + 原始槽位备份
    coach_slots_state: Option<(TransferUnlockState, Option<(i32, i32)>)>,
    // 生涯模式教练市场全员 5★ 生成 Hook
    coach_5star_state: Option<TransferUnlockState>,
    // 生涯模式转会名单 / 全球员瞬间探查完毕 Hook
    instant_scout_state: Option<TransferUnlockState>,
    // 生涯模式随时续约合同补丁 (解除「无意进行合同谈判」白名单 + 180 天续约冷却 + 谈判失败冷却)
    contract_renewal_state: Option<TransferUnlockState>,
    // 生涯模式全队比赛状态永远火热补丁 (PFM::ComputeFormScore -> 100, PFM::ScoreToTier -> 5 / +2总评)
    form_hot_state: Option<TransferUnlockState>,
    // 生涯模式 7 项独立士气锁定补丁备份 (与 ALL_MORALE_PILLARS 0..7 一一对应)
    morale_lock_states: [Option<(usize, Vec<u8>)>; 7],
    // 局内黑哨特权 Hook (我方犯规不吃牌 / 我方犯规不吹哨 / 对面禁区内一碰就点球)
    black_whistle_state: Option<TransferUnlockState>,
    our_stamina_flag: Arc<AtomicBool>,
    opp_drain_flag: Arc<AtomicBool>,
    unlimited_subs_flag: Arc<AtomicBool>,
    mad_dog_flag: Arc<AtomicBool>,
    black_whistle_flag: Arc<AtomicBool>,
    team_mode: Arc<Mutex<String>>,
    worker_stop: Arc<AtomicBool>,
    worker_thread: Option<JoinHandle<()>>,
    // 我方全员 99 属性备份: (pdata_addr, fatigue_addr) -> (原始 34 项 i32, 原始 34 项 f32)
    attr_backup: HashMap<usize, (usize, [i32; 34], [f32; 34])>,
    // 对手 0 体力时临时降速备份: fatigue_addr -> 原始运动属性 (accel/sprint/agility/balance/reactions/stamina)
    opp_athletic_backup: Arc<Mutex<HashMap<usize, [f32; 6]>>>,
    // 无限换人备份: team_sub_addr -> 原始 8 个 i32 换人计数
    sub_backup: Arc<Mutex<HashMap<usize, [i32; 8]>>>,
    // DisableFatigueOnControlledPlayer (p20+0x101) 原始值备份
    ctrl_fatigue_flag_backup: Option<(usize, u8)>,
    // 我方全员 5★ 花式备份: (pdata_addr, orig_pdata, Option<(sync_addr, orig_sync)>)
    skill_backup: Vec<(usize, i32, Option<(usize, i32)>)>,
    // 局内 PlayStyles / PlayStyle+ 备份: pdata_addr -> 原始 47 字节 (pdata+0x1C4..+0x1F2)
    playstyle_backup: HashMap<usize, [u8; 47]>,
    // 疯狗逼抢模式原始字节备份: Vec<(addr, orig_bytes)>，关闭时 100% 精确还原
    mad_dog_backup: Vec<(usize, Vec<u8>)>,
    // Cat 1 进阶玩法状态追踪
    pub mad_dog_press_enabled: bool,
    pub bw_no_cards: bool,
    pub bw_no_fouls: bool,
    pub bw_opp_box_pk: bool,
    pub bench_9_enabled: bool,
    pub unlock_transfers_enabled: bool,
    pub squad_cap_expanded: bool,
    pub unlimited_coach_slots: bool,
    pub coach_market_5star: bool,
    pub instant_scout_enabled: bool,
    pub unlock_contract_renewal_enabled: bool,
    pub lock_form_hot_enabled: bool,
    /// 7 项独立士气锁定开关状态 (顺序对应 ALL_MORALE_PILLARS)
    pub morale_locks: [bool; 7],
    pub no_kick_error: bool,
    pub force_shot_side: i32, // -2=关(默认), 1=左角, 2=右角
    pub no_cpu_gk_rush: bool,
    pub penalty_overlay: bool,
    pub disable_home_goal: bool,
    pub disable_away_goal: bool,
    pub golden_home: bool,
    pub golden_away: bool,
    pub home_goal_val: i32,
    pub away_goal_val: i32,
}

impl Trainer {
    pub fn new(cfg: Config) -> Self {
        let mode = cfg.stamina.team_mode.clone();
        Self {
            cfg,
            proc: None,
            gameplay_ptr_addr: 0,
            timer_patch: None,
            goal_hook: None,
            bus_hook: None,
            transfer_unlock: None,
            squad_cap_state: None,
            coach_slots_state: None,
            coach_5star_state: None,
            instant_scout_state: None,
            contract_renewal_state: None,
            form_hot_state: None,
            morale_lock_states: std::array::from_fn(|_| None),
            black_whistle_state: None,
            our_stamina_flag: Arc::new(AtomicBool::new(false)),
            opp_drain_flag: Arc::new(AtomicBool::new(false)),
            unlimited_subs_flag: Arc::new(AtomicBool::new(false)),
            mad_dog_flag: Arc::new(AtomicBool::new(false)),
            black_whistle_flag: Arc::new(AtomicBool::new(false)),
            team_mode: Arc::new(Mutex::new(mode)),
            worker_stop: Arc::new(AtomicBool::new(false)),
            worker_thread: None,
            attr_backup: HashMap::new(),
            opp_athletic_backup: Arc::new(Mutex::new(HashMap::new())),
            sub_backup: Arc::new(Mutex::new(HashMap::new())),
            ctrl_fatigue_flag_backup: None,
            skill_backup: Vec::new(),
            playstyle_backup: HashMap::new(),
            mad_dog_backup: Vec::new(),
            mad_dog_press_enabled: false,
            bw_no_cards: false,
            bw_no_fouls: false,
            bw_opp_box_pk: false,
            bench_9_enabled: false,
            unlock_transfers_enabled: false,
            squad_cap_expanded: false,
            unlimited_coach_slots: false,
            coach_market_5star: false,
            instant_scout_enabled: false,
            unlock_contract_renewal_enabled: false,
            lock_form_hot_enabled: false,
            morale_locks: [false; 7],
            no_kick_error: false,
            force_shot_side: -2,
            no_cpu_gk_rush: false,
            penalty_overlay: false,
            disable_home_goal: false,
            disable_away_goal: false,
            golden_home: false,
            golden_away: false,
            home_goal_val: 1,
            away_goal_val: 1,
        }
    }

    pub fn attach(&mut self) -> Result<String> {
        self.detach();
        let p = GameProcess::attach(&self.cfg.process_name, &self.cfg.module_name)?;
        let gp_addr = resolve_gameplay_ptr(&p, &self.cfg);
        self.gameplay_ptr_addr = gp_addr;
        // 自动检测 FC27.exe 是否残留上次未解冻的 0xEB 补丁，确保连接后可直接一键解冻
        let mut pre_frozen = false;
        if let Ok(patch) = parse_hex_bytes(&self.cfg.freeze_timer.patch_bytes) {
            if let Ok(hit) = p.aob_scan(&self.cfg.freeze_timer.signature) {
                let addr = (hit as i64 + self.cfg.freeze_timer.offset) as usize;
                let mut cur = vec![0u8; patch.len()];
                if p.read_bytes(addr, &mut cur).is_ok() && cur == patch && patch == [0xEB] {
                    self.timer_patch = Some(TimerPatch { addr, original: vec![0x74] });
                    pre_frozen = true;
                }
            }
        }
        // 自动检测 FC27.exe 是否残留上次未清理的 CheckerGoalScored Hook (0xE9)
        if let Ok(hit) = p.aob_scan(GOAL_CHECKER_SIG) {
            let hook_addr = hit + 15;
            let mut cur = [0u8; 1];
            if p.read_bytes(hook_addr, &mut cur).is_ok() && cur[0] == 0xE9 {
                self.goal_hook = Some((hook_addr, p.module_base + GOAL_CAVE_RVA));
            }
        }
        // 自动检测 FC27.exe 是否残留上次未清理的 Bus_1bb9090 替补/换人 Hook (0xE9)
        let bus_addr = p.aob_scan(BUS_HOOK_SIG).unwrap_or(p.module_base + BUS_HOOK_FALLBACK_RVA);
        let bus_cave = p.module_base + BUS_CAVE_RVA;
        let mut cur_bus = [0u8; 5];
        if p.read_bytes(bus_addr, &mut cur_bus).is_ok() && cur_bus[0] == 0xE9 {
            let rel = i32::from_le_bytes(cur_bus[1..5].try_into().unwrap());
            if (bus_addr as i64 + 5 + rel as i64) as usize == bus_cave {
                self.bus_hook = Some((bus_addr, bus_cave));
                let bv = p.read::<u32>(bus_cave + 0x80).unwrap_or(0);
                let sv = p.read::<u32>(bus_cave + 0x84).unwrap_or(0);
                self.bench_9_enabled = bv != 0;
                self.unlimited_subs_flag.store(sv != 0, Ordering::Relaxed);
            }
        }
        // 自动检测 FC27.exe 是否残留上次未清理的生涯转会解锁 Hook
        let buy_addr = p.module_base + EVAL_BUY_FALLBACK_RVA;
        let xfer_cave = p.module_base + TRANSFER_CAVE_RVA;
        let mut cur_buy = [0u8; 5];
        if p.read_bytes(buy_addr, &mut cur_buy).is_ok() && cur_buy[0] == 0xE9 {
            let rel = i32::from_le_bytes(cur_buy[1..5].try_into().unwrap());
            if (buy_addr as i64 + 5 + rel as i64) as usize == xfer_cave {
                let mut patches = vec![
                    (buy_addr, EVAL_BUY_ORIG.to_vec()),
                    (p.module_base + EVAL_PRE_FALLBACK_RVA, EVAL_PRE_ORIG.to_vec()),
                    (p.module_base + EVAL_LOAN_TOP_FALLBACK_RVA, EVAL_LOAN_TOP_ORIG.to_vec()),
                    (p.module_base + EVAL_LOAN_BODY_FALLBACK_RVA, EVAL_LOAN_BODY_ORIG.to_vec()),
                    (p.module_base + WILLING_FALLBACK_RVA, WILLING_ORIG.to_vec()),
                    (p.module_base + CANBUY_CHAL_FALLBACK_RVA, CANBUY_CHAL_ORIG.to_vec()),
                    (p.module_base + CANBUY_CHAL_FALLBACK_RVA + 0x1E, CANBUY_BLK_ORIG.to_vec()),
                ];
                let lob_addr = p.module_base + LOB_INTEREST_FALLBACK_RVA;
                let mut cur_lob = [0u8; 10];
                if p.read_bytes(lob_addr, &mut cur_lob).is_ok() && cur_lob == LOB_INTEREST_PATCH {
                    patches.push((lob_addr, LOB_INTEREST_ORIG.to_vec()));
                }
                self.transfer_unlock = Some(TransferUnlockState { cave_addr: xfer_cave, patches });
                self.unlock_transfers_enabled = true;
            }
        }
        // 自动检测 FC27.exe 是否残留上次未清理的球队人数上限扩充 Hook
        let cap_addr = p.module_base + SQUAD_CAP_LOADER_FALLBACK_RVA;
        let cap_cave = p.module_base + SQUAD_CAP_CAVE_RVA;
        let mut cur_cap = [0u8; 5];
        if p.read_bytes(cap_addr, &mut cur_cap).is_ok() && cur_cap[0] == 0xE9 {
            let rel = i32::from_le_bytes(cur_cap[1..5].try_into().unwrap());
            if (cap_addr as i64 + 5 + rel as i64) as usize == cap_cave {
                self.squad_cap_state = Some(TransferUnlockState {
                    cave_addr: cap_cave,
                    patches: vec![
                        (cap_addr, SQUAD_CAP_LOADER_ORIG.to_vec()),
                        (p.module_base + TEAM_PLAYER_AT_FALLBACK_RVA, TEAM_PLAYER_AT_ORIG.to_vec()),
                    ],
                });
                self.squad_cap_expanded = true;
            }
        }
        // 自动检测 FC27.exe 是否残留上次未清理的教练不限数量 / 5星教练市场 / 瞬间探查 Hook
        let ccalc_addr = p.module_base + COACH_CALC_FALLBACK_RVA;
        let ccalc_cave = p.module_base + COACH_SLOTS_CAVE_RVA;
        let mut cur5 = [0u8; 5];
        if p.read_bytes(ccalc_addr, &mut cur5).is_ok() && cur5[0] == 0xE9 {
            let rel = i32::from_le_bytes(cur5[1..5].try_into().unwrap());
            if (ccalc_addr as i64 + 5 + rel as i64) as usize == ccalc_cave {
                self.coach_slots_state = Some((
                    TransferUnlockState {
                        cave_addr: ccalc_cave,
                        patches: vec![
                            (p.module_base + COACH_HIRE_CHK_FALLBACK_RVA, COACH_HIRE_CHK_ORIG.to_vec()),
                            (ccalc_addr, COACH_CALC_ORIG.to_vec()),
                            (p.module_base + COACH_MAX_LOAD_FALLBACK_RVA, COACH_MAX_LOAD_ORIG.to_vec()),
                        ],
                    },
                    None,
                ));
                self.unlimited_coach_slots = true;
            }
        }
        let cgen_addr = p.module_base + COACH_GEN_FALLBACK_RVA;
        let cgen_cave = p.module_base + COACH_5STAR_CAVE_RVA;
        if p.read_bytes(cgen_addr, &mut cur5).is_ok() && cur5[0] == 0xE9 {
            let rel = i32::from_le_bytes(cur5[1..5].try_into().unwrap());
            if (cgen_addr as i64 + 5 + rel as i64) as usize == cgen_cave {
                self.coach_5star_state = Some(TransferUnlockState {
                    cave_addr: cgen_cave,
                    patches: vec![(cgen_addr, COACH_GEN_ORIG.to_vec())],
                });
                self.coach_market_5star = true;
            }
        }
        let sck_addr = p.module_base + SCOUT_KNOW_FALLBACK_RVA;
        let sck_cave = p.module_base + INSTANT_SCOUT_CAVE_RVA;
        if p.read_bytes(sck_addr, &mut cur5).is_ok() && cur5[0] == 0xE9 {
            let rel = i32::from_le_bytes(cur5[1..5].try_into().unwrap());
            if (sck_addr as i64 + 5 + rel as i64) as usize == sck_cave {
                self.instant_scout_state = Some(TransferUnlockState {
                    cave_addr: sck_cave,
                    patches: vec![
                        (sck_addr, SCOUT_KNOW_ORIG.to_vec()),
                        (p.module_base + SCOUT_CACHE_FALLBACK_RVA, SCOUT_CACHE_ORIG.to_vec()),
                        (p.module_base + SCOUT_GETK_FALLBACK_RVA, SCOUT_GETK_ORIG.to_vec()),
                    ],
                });
                self.instant_scout_enabled = true;
            }
        }
        // 自动检测 FC27.exe 是否残留上次未清理的「随时续约合同」补丁
        let cr_addr = p.module_base + CONTRACT_CAN_RENEG_RVA;
        let mut cur_cr = [0u8; 7];
        if p.read_bytes(cr_addr, &mut cur_cr).is_ok() && cur_cr == CONTRACT_CAN_RENEG_PATCH {
            self.contract_renewal_state = Some(TransferUnlockState {
                cave_addr: 0,
                patches: vec![
                    (p.module_base + CONTRACT_CAN_RENEG_RVA, CONTRACT_CAN_RENEG_ORIG.to_vec()),
                    (p.module_base + CONTRACT_ALLOWED_RVA, CONTRACT_ALLOWED_ORIG.to_vec()),
                    (p.module_base + CONTRACT_FLAG80_RVA, CONTRACT_FLAG80_ORIG.to_vec()),
                    (p.module_base + CONTRACT_FLAG100_RVA, CONTRACT_FLAG100_ORIG.to_vec()),
                ],
            });
            self.unlock_contract_renewal_enabled = true;
        }
        // 自动检测 FC27.exe 是否残留上次未清理的「全队比赛状态永远火热」补丁
        let pfm_score_addr = p.module_base + PFM_COMPUTE_SCORE_RVA;
        let mut cur_pfm = [0u8; 8];
        if p.read_bytes(pfm_score_addr, &mut cur_pfm).is_ok() && cur_pfm == PFM_COMPUTE_SCORE_PATCH {
            self.form_hot_state = Some(TransferUnlockState {
                cave_addr: 0,
                patches: vec![
                    (p.module_base + PFM_COMPUTE_SCORE_RVA, PFM_COMPUTE_SCORE_ORIG.to_vec()),
                    (p.module_base + PFM_SCORE_TO_TIER_RVA, PFM_SCORE_TO_TIER_ORIG.to_vec()),
                ],
            });
            self.lock_form_hot_enabled = true;
        }
        // 逐项自动检测 FC27.exe 是否残留上次未清理的 7 项士气锁定补丁
        for pillar in ALL_MORALE_PILLARS {
            let idx = pillar.index();
            let (rva, orig, patch) = pmm_pillar_spec(pillar);
            let addr = p.module_base + rva;
            let mut cur = vec![0u8; orig.len()];
            if p.read_bytes(addr, &mut cur).is_ok() && cur.as_slice() == patch {
                self.morale_lock_states[idx] = Some((addr, orig.to_vec()));
                self.morale_locks[idx] = true;
            }
        }
        // 自动检测 FC27.exe 是否残留上次未清理的黑哨 Hook：先恢复原始字节，稍后按残留开关用新版跳板重装（确保热更新后立即生效）
        let bw_eval_addr = p.module_base + BW_EVAL_RVA;
        let bw_cave = p.module_base + BLACK_WHISTLE_CAVE_RVA;
        let mut cur_bw = [0u8; 5];
        let mut pre_bw = (false, false, false);
        if p.read_bytes(bw_eval_addr, &mut cur_bw).is_ok() && cur_bw[0] == 0xE9 {
            let rel = i32::from_le_bytes(cur_bw[1..5].try_into().unwrap());
            let dest = (bw_eval_addr as i64 + 5 + rel as i64) as usize;
            if dest >= bw_cave && dest < bw_cave + 0x480 {
                pre_bw = (
                    p.read::<u32>(bw_cave + 0x04).unwrap_or(0) != 0,
                    p.read::<u32>(bw_cave + 0x08).unwrap_or(0) != 0,
                    p.read::<u32>(bw_cave + 0x0C).unwrap_or(0) != 0,
                );
                let _ = p.patch_code(bw_eval_addr, &BW_EVAL_ORIG);
                let _ = p.patch_code(p.module_base + BW_CARD_RVA, &BW_CARD_ORIG);
                let _ = p.patch_code(p.module_base + BW_FIN_RVA, &BW_FIN_ORIG);
                let _ = p.patch_code(p.module_base + BW_FOUL_RVA, &BW_FOUL_ORIG);
                let _ = p.patch_code(p.module_base + BW_PRE_RVA, &BW_PRE_ORIG);
            }
        }
        let msg = format!(
            "已连接 {} (PID {}), 基址 {:#X}, g_Gameplay=+{:#X}{}",
            self.cfg.process_name,
            p.pid,
            p.module_base,
            gp_addr.saturating_sub(p.module_base),
            if pre_frozen { " [检测到比赛时间已冻结，可随时解除]" } else { "" }
        );
        self.proc = Some(Arc::new(p));
        if pre_bw.0 || pre_bw.1 || pre_bw.2 {
            self.bw_no_cards = pre_bw.0;
            self.bw_no_fouls = pre_bw.1;
            self.bw_opp_box_pk = pre_bw.2;
            let _ = self.sync_black_whistle_flags();
        }
        Ok(msg)
    }

    pub fn detach(&mut self) {
        let _ = self.set_timer_frozen(false);
        let _ = self.set_our_team_99(false);
        let _ = self.set_our_team_5star_skills(false);
        let _ = self.restore_playstyles_in_match();
        let _ = self.set_disable_kick_error(false);
        let _ = self.set_force_shot_side(-2);
        let _ = self.set_disable_cpu_gk_rush(false);
        let _ = self.set_penalty_overlay(false);
        let _ = self.set_disabled_goals(false, false);
        let _ = self.set_golden_goal(false, false);
        let _ = self.set_goal_value(1, 1);
        let _ = self.set_mad_dog_press(false);
        let _ = self.disable_all_black_whistle();
        let _ = self.set_unlimited_subs(false);
        let _ = self.set_bench_9(false);
        let _ = self.set_unlock_transfers(false);
        let _ = self.set_expand_squad_cap(false);
        let _ = self.set_unlimited_coach_slots(false);
        let _ = self.set_coach_market_5star(false);
        let _ = self.set_instant_scout(false);
        let _ = self.set_unlock_contract_renewal(false);
        let _ = self.set_lock_form_hot(false);
        let _ = self.set_all_morale_locks(false);
        let _ = self.set_infinite_stamina(false);
        let _ = self.set_opp_zero_stamina(false);
        self.our_stamina_flag.store(false, Ordering::Relaxed);
        self.opp_drain_flag.store(false, Ordering::Relaxed);
        self.unlimited_subs_flag.store(false, Ordering::Relaxed);
        self.mad_dog_flag.store(false, Ordering::Relaxed);
        self.black_whistle_flag.store(false, Ordering::Relaxed);
        self.stop_worker();
        self.proc = None;
        self.gameplay_ptr_addr = 0;
    }

    /// 一键恢复本场比赛的全部局内修改（时间/体力/规则/99属性/5★花式/比赛风格/进阶玩法）
    pub fn reset_all_match_mods(&mut self) -> Result<String> {
        let _ = self.proc()?;
        let _ = self.set_timer_frozen(false);
        let _ = self.set_clock_speed(1.0);
        let _ = self.set_infinite_stamina(false);
        let _ = self.set_opp_zero_stamina(false);
        let _ = self.set_mad_dog_press(false);
        let _ = self.disable_all_black_whistle();
        let _ = self.set_unlimited_subs(false);
        let _ = self.set_bench_9(false);
        let _ = self.set_fatigue_multiplier(1.0);
        let _ = self.set_our_team_99(false);
        let _ = self.set_our_team_5star_skills(false);
        let _ = self.restore_playstyles_in_match();
        let _ = self.set_house_rules_attr_delta(0.0);
        let _ = self.set_disable_kick_error(false);
        let _ = self.set_force_shot_side(-2);
        let _ = self.set_disable_cpu_gk_rush(false);
        let _ = self.set_penalty_overlay(false);
        let _ = self.set_disabled_goals(false, false);
        let _ = self.set_golden_goal(false, false);
        let _ = self.set_goal_value(1, 1);
        Ok("已恢复本场比赛全部局内修改为默认状态（时间已解冻、体力/属性/花式/风格/规则已还原）".into())
    }

    pub fn is_attached(&self) -> bool {
        self.proc.as_ref().is_some_and(|p| p.is_alive())
    }

    pub fn attached_pid(&self) -> Option<u32> {
        self.proc.as_ref().and_then(|p| p.is_alive().then_some(p.pid))
    }

    pub fn has_stale_proc(&self) -> bool {
        self.proc.as_ref().is_some_and(|p| !p.is_alive())
    }

    pub fn team_mode(&self) -> String {
        self.team_mode.lock().clone()
    }

    pub fn set_team_mode(&mut self, mode: &str) {
        *self.team_mode.lock() = mode.to_string();
    }

    fn proc(&self) -> Result<Arc<GameProcess>> {
        match &self.proc {
            Some(p) => Ok(p.clone()),
            None => bail!("尚未连接游戏进程"),
        }
    }

    fn ensure_worker(&mut self) -> Result<()> {
        if self.worker_thread.is_some() {
            return Ok(());
        }
        let p = self.proc()?;
        let gp_addr = self.gameplay_ptr_addr;
        if gp_addr == 0 {
            bail!("未定位到 g_Gameplay 指针");
        }
        let scfg = self.cfg.stamina.clone();
        let mode = self.team_mode.clone();
        let our_flag = self.our_stamina_flag.clone();
        let opp_flag = self.opp_drain_flag.clone();
        let subs_flag = self.unlimited_subs_flag.clone();
        let press_flag = self.mad_dog_flag.clone();
        let bw_flag = self.black_whistle_flag.clone();
        let bw_cave = p.module_base + BLACK_WHISTLE_CAVE_RVA;
        let opp_bk = self.opp_athletic_backup.clone();
        let sub_bk = self.sub_backup.clone();
        let stop = self.worker_stop.clone();
        stop.store(false, Ordering::Relaxed);
        self.worker_thread = Some(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let our = our_flag.load(Ordering::Relaxed);
                let opp = opp_flag.load(Ordering::Relaxed);
                let unlim = subs_flag.load(Ordering::Relaxed);
                let mad_dog = press_flag.load(Ordering::Relaxed);
                let bw = bw_flag.load(Ordering::Relaxed);
                if our || opp {
                    let m = mode.lock().clone();
                    let _ = apply_stamina_tick(&p, gp_addr, &scfg, &m, our, opp, &opp_bk);
                }
                if unlim {
                    let m = mode.lock().clone();
                    let _ = apply_unlimited_subs_tick(&p, gp_addr, &scfg, &m, &sub_bk);
                }
                if mad_dog {
                    let m = mode.lock().clone();
                    let _ = apply_mad_dog_press_tick(&p, gp_addr, &scfg, &m);
                }
                if bw {
                    let m = mode.lock().clone();
                    let _ = apply_black_whistle_sync_tick(&p, gp_addr, &scfg, &m, bw_cave);
                }
                std::thread::sleep(Duration::from_millis(scfg.interval_ms));
            }
        }));
        Ok(())
    }

    fn stop_worker(&mut self) {
        self.worker_stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.worker_thread.take() {
            let _ = h.join();
        }
    }

    pub fn read_match_info(&self) -> Option<MatchInfo> {
        let p = self.proc.as_ref()?;
        read_match_info_raw(p, self.gameplay_ptr_addr, &self.cfg.stamina, &self.team_mode.lock())
    }

    // ============================================================
    // 1. 冻结 / 解冻比赛时间
    // ============================================================
    pub fn timer_frozen(&self) -> bool {
        self.timer_patch.is_some()
    }

    pub fn set_timer_frozen(&mut self, freeze: bool) -> Result<()> {
        if freeze {
            if self.timer_frozen() {
                return Ok(());
            }
            let p = self.proc()?;
            let c = &self.cfg.freeze_timer;
            let patch = parse_hex_bytes(&c.patch_bytes)?;
            let addr = (p.aob_scan(&c.signature)? as i64 + c.offset) as usize;
            let mut original = vec![0u8; patch.len()];
            p.read_bytes(addr, &mut original)?;
            if original == patch && patch == [0xEB] {
                original = vec![0x74];
            }
            p.patch_code(addr, &patch)?;
            self.timer_patch = Some(TimerPatch { addr, original });
        } else if let Some(tp) = self.timer_patch.take() {
            if let Some(p) = &self.proc {
                p.patch_code(tp.addr, &tp.original)?;
            }
        } else if let Some(p) = &self.proc {
            // 即使本地未记录 timer_patch，也主动扫描并还原残留的 0xEB 补丁
            let c = &self.cfg.freeze_timer;
            if let (Ok(patch), Ok(hit)) = (parse_hex_bytes(&c.patch_bytes), p.aob_scan(&c.signature)) {
                let addr = (hit as i64 + c.offset) as usize;
                let mut cur = vec![0u8; patch.len()];
                if p.read_bytes(addr, &mut cur).is_ok() && cur == patch && patch == [0xEB] {
                    p.patch_code(addr, &[0x74])?;
                }
            }
        }
        Ok(())
    }

    // ============================================================
    // 2. 比赛时间流速倍率 (MatchClock + 0x70)
    // ============================================================
    pub fn set_clock_speed(&self, mult: f32) -> Result<String> {
        let p = self.proc()?;
        let clock = get_match_clock(&p, self.gameplay_ptr_addr)?;
        p.write::<f32>(clock + 0x70, mult.clamp(0.0, 20.0))?;
        Ok(format!("比赛时间流速已设为 {mult:.2}x"))
    }

    // ============================================================
    // 3. 跳转到指定比赛分钟 (MatchClock::SetMinute 逆公式)
    // ============================================================
    pub fn jump_to_minute(&self, target_min: u32) -> Result<String> {
        let p = self.proc()?;
        let clock = get_match_clock(&p, self.gameplay_ptr_addr)?;
        let (half, base_min): (u32, f32) = if target_min <= 45 {
            (0, 0.0)
        } else if target_min <= 90 {
            (1, 45.0)
        } else if target_min <= 105 {
            (2, 90.0)
        } else {
            (3, 105.0)
        };
        let scale: f32 = p.read(clock + 0x3C)?;
        if scale <= 0.0001 {
            bail!("MatchClock 倍率异常，请确认正在比赛中");
        }
        // MatchClock::GetElapsed: display_sec = prev_sec + (raw / 60.0) * scale
        let raw = ((target_min as f32 - base_min) * 60.0) * 60.0 / scale;
        p.write::<u32>(clock + 0x4C, half)?;
        p.write::<f32>(clock + 0x24, raw.max(0.0))?;
        p.write::<f32>(clock + 0x28, raw.max(0.0))?;
        Ok(format!("已将比赛时间跳转至 {target_min}:00"))
    }

    // ============================================================
    // 4. 一键结束当前半场 (lxTriggerHalfEndRuleChecker: Rules+0x16C4 = 0x10)
    // ============================================================
    pub fn trigger_half_end(&self) -> Result<String> {
        let p = self.proc()?;
        let rules = get_match_rules(&p, self.gameplay_ptr_addr)?;
        p.write::<u32>(rules + 0x16C4, 0x10)?;
        Ok("已触发结束当前半场".into())
    }

    // ============================================================
    // 5. 实时比分修改:
    //    - 0x21470dc -> 0x6aee650 -> FrameData HUD 实时比分牌读取 tbl + team*0x238F8 + 0x226B0
    //    - 0x119C540 MatchRules::GetTeamScore 读取 tbl + team*0x238F8 + 0x22D74
    //    - 0x2257512 每次统计刷新时会把队员数组 (*(tbl+0x10))[i] 的 +0xA0 / +0x3DC 求和写回以上两处
    //    因此必须四处同步写入，HUD 比分牌与终场比分才能立即生效且不被回写！
    // ============================================================
    pub fn adjust_score(&self, team: u32, delta: i32) -> Result<String> {
        if team > 1 {
            bail!("team 只能是 0(主队) 或 1(客队)");
        }
        let p = self.proc()?;
        let rules = get_match_rules(&p, self.gameplay_ptr_addr)?;
        let score_tbl = get_score_table(&p, rules)?;
        let team_base = score_tbl + team as usize * 0x238F8;
        let slot_total = team_base + 0x226B0;
        let slot_weighted = team_base + 0x22D74;
        let cur_total: i32 = p.read(slot_total)?;
        let cur_weighted: i32 = p.read(slot_weighted).unwrap_or(cur_total);
        let actual_delta = if delta < 0 {
            delta.max(-cur_total)
        } else {
            delta
        };
        if actual_delta == 0 {
            let side = if team == 0 { "主队" } else { "客队" };
            return Ok(format!("{side}比分已为 0"));
        }
        let next_total = (cur_total + actual_delta).max(0);
        let next_weighted = (cur_weighted + actual_delta).max(0);
        p.write::<i32>(slot_total, next_total)?;
        p.write::<i32>(slot_weighted, next_weighted)?;

        // 同步修改队员进球统计，防止 0x2257512 重新汇总时把比分覆盖回去
        if let (Ok(arr), Ok(cnt)) = (p.read::<u64>(team_base + 0x10), p.read::<i32>(team_base + 0x30)) {
            if is_valid_ptr(arr) && cnt > 0 && cnt <= 32 {
                if actual_delta > 0 {
                    // 加分：记在首位有效场上队员（优先非门将 idx=10 或 1，否则 0）
                    let mut target_ep = 0usize;
                    for &idx in &[10i32, 9, 8, 1, 0] {
                        if idx < cnt {
                            if let Ok(ep) = p.read::<u64>(arr as usize + idx as usize * 8) {
                                if is_valid_ptr(ep) {
                                    target_ep = ep as usize;
                                    break;
                                }
                            }
                        }
                    }
                    if target_ep != 0 {
                        if let Ok(v) = p.read::<i32>(target_ep + 0xA0) {
                            let _ = p.write::<i32>(target_ep + 0xA0, v + actual_delta);
                        }
                        if let Ok(v) = p.read::<i32>(target_ep + 0x3DC) {
                            let _ = p.write::<i32>(target_ep + 0x3DC, v + actual_delta);
                        }
                    }
                } else {
                    // 减分：从已有进球的队员中依次扣减
                    let mut rem = -actual_delta;
                    for i in 0..cnt as usize {
                        if rem <= 0 {
                            break;
                        }
                        let Ok(ep) = p.read::<u64>(arr as usize + i * 8) else { continue };
                        if !is_valid_ptr(ep) {
                            continue;
                        }
                        let cur_a0 = p.read::<i32>(ep as usize + 0xA0).unwrap_or(0);
                        let cur_dc = p.read::<i32>(ep as usize + 0x3DC).unwrap_or(0);
                        let avail = cur_a0.max(cur_dc);
                        if avail > 0 {
                            let take = rem.min(avail);
                            let _ = p.write::<i32>(ep as usize + 0xA0, (cur_a0 - take).max(0));
                            let _ = p.write::<i32>(ep as usize + 0x3DC, (cur_dc - take).max(0));
                            rem -= take;
                        }
                    }
                }
            }
        }

        let side = if team == 0 { "主队" } else { "客队" };
        Ok(format!("{side}比分已实时修改: {cur_total} → {next_total}"))
    }

    // ============================================================
    // 6. 我方无限体力 & 对手全员空体力 & 疲劳消耗倍率
    // ============================================================
    pub fn infinite_stamina(&self) -> bool {
        self.our_stamina_flag.load(Ordering::Relaxed)
    }

    pub fn set_infinite_stamina(&mut self, on: bool) -> Result<()> {
        if on {
            self.proc()?;
            self.our_stamina_flag.store(true, Ordering::Relaxed);
            self.sync_ctrl_fatigue_flag();
            self.ensure_worker()?;
            // 立即生效一次，不用等下个轮询周期
            if let Some(p) = &self.proc {
                let m = self.team_mode.lock().clone();
                let _ = apply_stamina_tick(
                    p,
                    self.gameplay_ptr_addr,
                    &self.cfg.stamina,
                    &m,
                    true,
                    self.opp_zero_stamina(),
                    &self.opp_athletic_backup,
                );
            }
        } else {
            self.our_stamina_flag.store(false, Ordering::Relaxed);
            // 关闭无限体力时恢复引擎原生的 m_bDisableFatigue (+0xB4 = 0)
            if let Some(p) = &self.proc {
                let m = self.team_mode.lock().clone();
                let _ = clear_disable_fatigue_flag(p, self.gameplay_ptr_addr, &self.cfg.stamina, &m);
            }
            self.sync_ctrl_fatigue_flag();
        }
        Ok(())
    }

    pub fn opp_zero_stamina(&self) -> bool {
        self.opp_drain_flag.load(Ordering::Relaxed)
    }

    pub fn set_opp_zero_stamina(&mut self, on: bool) -> Result<()> {
        if on {
            let p = self.proc()?;
            self.opp_drain_flag.store(true, Ordering::Relaxed);
            self.sync_ctrl_fatigue_flag();
            self.ensure_worker()?;
            let m = self.team_mode.lock().clone();
            let _ = apply_stamina_tick(
                &p,
                self.gameplay_ptr_addr,
                &self.cfg.stamina,
                &m,
                self.infinite_stamina(),
                true,
                &self.opp_athletic_backup,
            );
        } else {
            self.opp_drain_flag.store(false, Ordering::Relaxed);
            if let Some(p) = &self.proc {
                restore_opp_athletic_backup(p, &self.opp_athletic_backup);
            }
            self.sync_ctrl_fatigue_flag();
        }
        Ok(())
    }

    /// 只要开启我方无限体力或对手 0 体力，就临时关闭竞技模式的 DisableFatigueOnControlledPlayer (p20+0x101)，
    /// 避免对手持球/防守球员靠系统开关免疫体力惩罚；两者都关闭时恢复原值。
    fn sync_ctrl_fatigue_flag(&mut self) {
        let need_off = self.infinite_stamina() || self.opp_zero_stamina();
        let Some(p) = &self.proc else { return };
        if need_off {
            if self.ctrl_fatigue_flag_backup.is_none() {
                if let Some(flag_addr) = resolve_disable_ctrl_fatigue_flag(p) {
                    if let Ok(orig) = p.read::<u8>(flag_addr) {
                        let _ = p.write::<u8>(flag_addr, 0);
                        self.ctrl_fatigue_flag_backup = Some((flag_addr, orig));
                    }
                }
            }
        } else if let Some((flag_addr, orig)) = self.ctrl_fatigue_flag_backup.take() {
            let _ = p.write::<u8>(flag_addr, orig);
        }
    }

    pub fn set_fatigue_multiplier(&self, mult: f32) -> Result<String> {
        let p = self.proc()?;
        let rules = get_match_rules(&p, self.gameplay_ptr_addr)?;
        let m = mult.clamp(0.0, 10.0);
        p.write::<f32>(rules + 0x2D28, m)?;
        p.write::<f32>(rules + 0x2D2C, m)?;
        Ok(format!("全局体力消耗倍率已设为 {m:.2}x"))
    }

    // ============================================================
    // 8. 比赛内我方全员 99 全属性
    //    同时写入 pdata+0xF4 (34 项 i32) 与 PlayerFatigue+0x678/+0x120 (34 项归一化 f32，
    //    0x19C8C55 每帧从 +0x678 复制到实时生效区 +0x120)
    // ============================================================
    pub fn our_team_99(&self) -> bool {
        !self.attr_backup.is_empty()
    }

    pub fn set_our_team_99(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            let mut restored = 0usize;
            for (pdata, (fatigue, orig_i, orig_f)) in self.attr_backup.drain() {
                for i in 0..34 {
                    let _ = p.write::<i32>(pdata + 0xF4 + i * 4, orig_i[i]);
                    let _ = p.write::<f32>(fatigue + 0x678 + i * 4, orig_f[i]);
                    let _ = p.write::<f32>(fatigue + 0x120 + i * 4, orig_f[i]);
                }
                restored += 1;
            }
            return Ok(format!("已恢复 {restored} 名球员的原始属性"));
        }
        let players = collect_our_players(&p, self.gameplay_ptr_addr, &self.cfg.stamina, &self.team_mode())?;
        if players.is_empty() {
            bail!("未在比赛中找到我方球员");
        }
        let mut count = 0usize;
        for pl in players {
            if self.attr_backup.contains_key(&pl.pdata) {
                continue;
            }
            let mut orig_i = [0i32; 34];
            let mut orig_f = [0f32; 34];
            let mut ok = true;
            for i in 0..34 {
                let v: i32 = p.read(pl.pdata + 0xF4 + i * 4).unwrap_or(-1);
                let fv: f32 = p.read(pl.fatigue + 0x678 + i * 4).unwrap_or(-1.0);
                if !(0..=120).contains(&v) || !(0.0..=1.2).contains(&fv) {
                    ok = false;
                    break;
                }
                orig_i[i] = v;
                orig_f[i] = fv;
            }
            if !ok {
                continue;
            }
            for i in 0..34 {
                let _ = p.write::<i32>(pl.pdata + 0xF4 + i * 4, 99);
                let _ = p.write::<f32>(pl.fatigue + 0x678 + i * 4, 0.99);
                let _ = p.write::<f32>(pl.fatigue + 0x120 + i * 4, 0.99);
            }
            self.attr_backup.insert(pl.pdata, (pl.fatigue, orig_i, orig_f));
            count += 1;
        }
        Ok(format!("已将我方 {count} 名场上球员全部 34 项属性拉满 99"))
    }

    // ============================================================
    // 9. 比赛内我方全员 5★ 花式 (pdata+0x234 & 同步指针 = 4)
    // ============================================================
    pub fn our_team_5star_skills(&self) -> bool {
        !self.skill_backup.is_empty()
    }

    pub fn set_our_team_5star_skills(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            let n = self.skill_backup.len();
            for (pdata, orig_pdata, sync) in self.skill_backup.drain(..) {
                let _ = p.write::<i32>(pdata + 0x234, orig_pdata);
                if let Some((sa, orig_sync)) = sync {
                    let _ = p.write::<i32>(sa, orig_sync);
                }
            }
            return Ok(format!("已恢复 {n} 名球员的原始花式星级"));
        }
        let players = collect_our_players(&p, self.gameplay_ptr_addr, &self.cfg.stamina, &self.team_mode())?;
        if players.is_empty() {
            bail!("未在比赛中找到我方球员");
        }
        let mut count = 0usize;
        let mut synced = 0usize;
        for pl in players {
            let orig_pdata: i32 = p.read(pl.pdata + 0x234).unwrap_or(-1);
            if !(0..=5).contains(&orig_pdata) {
                continue;
            }
            let _ = p.write::<i32>(pl.pdata + 0x234, 4); // 4 = 5★ Skill Moves
            // 同步写入实时动画花式等级 (0x6d97ff4: [[[[[player+0x98]+0x20]+0xB68]+0xF8]+0x48] -> *int)
            // 注意末级 int* 为 4 字节对齐 (如 0x8C83D654)，必须用 is_valid_ptr4
            let sync = resolve_skill_sync_addr(&p, pl.player).and_then(|sa| {
                let orig_sync: i32 = p.read(sa).ok()?;
                if (0..=5).contains(&orig_sync) {
                    let _ = p.write::<i32>(sa, 4);
                    synced += 1;
                    Some((sa, orig_sync))
                } else {
                    None
                }
            });
            self.skill_backup.push((pl.pdata, orig_pdata, sync));
            count += 1;
        }
        Ok(format!("已将我方 {count} 名球员花式技巧设为 5★（实时动画同步 {synced}/{count}）"))
    }

    // ============================================================
    // 10. 比赛内实时给当前我方全员赋予所选 PlayStyles / PlayStyle+
    //     (0x6d9cce1: pdata + 0x1C4 + bit = 1 或 2)，支持备份与恢复默认
    // ============================================================
    pub fn playstyles_modified(&self) -> bool {
        !self.playstyle_backup.is_empty()
    }

    pub fn apply_playstyles_in_match(&mut self, normal: &[u32], plus: &[u32]) -> Result<String> {
        if normal.is_empty() && plus.is_empty() {
            bail!("请先在「球员编辑」页勾选至少一个比赛风格");
        }
        let p = self.proc()?;
        let players = collect_our_players(&p, self.gameplay_ptr_addr, &self.cfg.stamina, &self.team_mode())?;
        if players.is_empty() {
            bail!("未在比赛中找到我方球员");
        }
        for pl in &players {
            if !self.playstyle_backup.contains_key(&pl.pdata) {
                let mut orig = [0u8; 47];
                if p.read_bytes(pl.pdata + 0x1C4, &mut orig).is_ok() {
                    self.playstyle_backup.insert(pl.pdata, orig);
                }
            }
            for &b in normal {
                if b <= 46 {
                    let _ = p.write::<u8>(pl.pdata + 0x1C4 + b as usize, 1);
                }
            }
            for &b in plus {
                if b <= 46 {
                    let _ = p.write::<u8>(pl.pdata + 0x1C4 + b as usize, 2);
                }
            }
        }
        Ok(format!(
            "已实时为我方 {} 名场上球员注入 {} 个普通风格 + {} 个金标 PlayStyle+（已备份原风格，可随时恢复）",
            players.len(),
            normal.len(),
            plus.len()
        ))
    }

    pub fn restore_playstyles_in_match(&mut self) -> Result<String> {
        if self.playstyle_backup.is_empty() {
            return Ok("当前没有需要恢复的局内比赛风格修改".into());
        }
        let p = self.proc()?;
        let mut restored = 0usize;
        for (pdata, orig) in self.playstyle_backup.drain() {
            if p.write_bytes(pdata + 0x1C4, &orig).is_ok() {
                restored += 1;
            }
        }
        Ok(format!("已恢复 {restored} 名球员的默认比赛风格"))
    }

    // ============================================================
    // 11. 比赛内全局属性增量 (House Rules Delta: MatchRules + 0x2CA0, 34 项 f32)
    // ============================================================
    pub fn set_house_rules_attr_delta(&self, delta: f32) -> Result<String> {
        let p = self.proc()?;
        let rules = get_match_rules(&p, self.gameplay_ptr_addr)?;
        for i in 0..34usize {
            p.write::<f32>(rules + 0x2CA0 + i * 4, delta)?;
        }
        Ok(format!("已设置全员局内属性增量 {:+.0}", delta))
    }

    // ============================================================
    // 12. Cat 1: 关闭射门/传球误差 (百发百中, lxDisableKickError @ 0x6D9E248)
    //     DebugFlags = *(g_Gameplay + 0x70); *(u64*)(DebugFlags + 0x18) = 0xF / 0
    // ============================================================
    pub fn set_disable_kick_error(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        let dbg = get_debug_flags(&p, self.gameplay_ptr_addr)?;
        p.write::<u64>(dbg + 0x18, if on { 0xF } else { 0 })?;
        self.no_kick_error = on;
        Ok(if on { "百发百中 (无射门/传球误差) 已开启" } else { "射门/传球误差已恢复默认" }.into())
    }

    // ============================================================
    // 13. Cat 1: 强制射门锁死角 (lxForceShotGoalSide @ 0x6D9FC5C)
    //     DebugFlags + 0xC40 (i32): 0=关闭, 1=左角, 2=右角
    // ============================================================
    pub fn set_force_shot_side(&mut self, side: i32) -> Result<String> {
        let p = self.proc()?;
        let dbg = get_debug_flags(&p, self.gameplay_ptr_addr)?;
        p.write::<i32>(dbg + 0xC40, side)?;
        self.force_shot_side = side;
        let label = match side {
            1 => "锁左死角",
            2 => "锁右死角",
            _ => "关闭 (恢复自由瞄准)",
        };
        Ok(format!("强制射门锁死角: {label}"))
    }

    // ============================================================
    // 14. Cat 1: 禁止 CPU 门将出击 (lxSetIsGKRushDisabledForCPU @ 0x6DB0B8C)
    //     DebugFlags + 0x563 (u8)
    // ============================================================
    pub fn set_disable_cpu_gk_rush(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        let dbg = get_debug_flags(&p, self.gameplay_ptr_addr)?;
        p.write::<u8>(dbg + 0x563, u8::from(on))?;
        self.no_cpu_gk_rush = on;
        Ok(if on { "已禁止 CPU 门将出击" } else { "CPU 门将出击已恢复正常" }.into())
    }

    // ============================================================
    // 15. Cat 1: 点球常驻瞄准辅助线 (lxSetAlwaysShowPenaltyKickOverlay @ 0x6DAFCA8)
    //     DebugFlags + 0x566 (u8)
    // ============================================================
    pub fn set_penalty_overlay(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        let dbg = get_debug_flags(&p, self.gameplay_ptr_addr)?;
        p.write::<u8>(dbg + 0x566, u8::from(on))?;
        self.penalty_overlay = on;
        Ok(if on { "点球常驻瞄准辅助线已开启" } else { "点球辅助线已恢复默认" }.into())
    }

    // ============================================================
    // 16. Cat 1: 球门封锁 / 禁止进球 (全模式通用：生涯模式 + 开球 + 特殊规则)
    //     原因：原版 MatchRules + 0x17E0/+0x17E8 仅在 House Rules 的
    //     CheckerInvalidGoalScored (0x2295790) 生效；常规生涯/开球比赛由
    //     CheckerGoalScored (0x22954FC) 直接判进球且不读 +0x17E0/+0x17E8。
    //     修复：在 CheckerGoalScored + 0xBE (0x22955BA, 6 字节) 安装可逆跳板到
    //     .text 尾部空闲零填充 (0x8C36580, 24 字节)，检查 [rdi + rbx*8 + 0x150]
    //     (即 MatchRules + 0x17E0 + scoring_team*8)：非 0 时将 rax 清零并走引擎
    //     原生 return false 分支 (0x229576F)，球进网不计分并直接改判门球/角球！
    //     语义：
    //       - team=0 (+0x17E0): 禁止主队进球 (封客队球门)
    //       - team=1 (+0x17E8): 禁止客队进球 (封主队球门)
    // ============================================================
    fn install_goal_hook(&mut self, p: &GameProcess) -> Result<()> {
        if self.goal_hook.is_some() {
            return Ok(());
        }
        let hit = p
            .aob_scan(GOAL_CHECKER_SIG)
            .map_err(|_| anyhow!("未定位到 CheckerGoalScored 特征码"))?;
        let hook_addr = hit + 15;
        let cave_addr = p.module_base + GOAL_CAVE_RVA;

        let mut cave_cur = [0u8; 24];
        p.read_bytes(cave_addr, &mut cave_cur)?;
        let cave_free = cave_cur.iter().all(|&b| b == 0)
            || cave_cur[..9] == [0x48, 0x83, 0xBC, 0xDF, 0x50, 0x01, 0x00, 0x00, 0x00];
        if !cave_free {
            bail!("代码洞穴 {cave_addr:#X} 非空，中止安装进球封锁补丁");
        }

        let rel_to_cave = cave_addr as i64 - (hook_addr as i64 + 5);
        let rel_back = (hook_addr as i64 + 6) - (cave_addr as i64 + 24);
        if !(i32::MIN as i64..=i32::MAX as i64).contains(&rel_to_cave)
            || !(i32::MIN as i64..=i32::MAX as i64).contains(&rel_back)
        {
            bail!("代码洞穴距离超出 rel32 范围");
        }

        let mut stub = [0u8; 24];
        // cmp qword ptr [rdi + rbx*8 + 0x150], 0
        stub[0..9].copy_from_slice(&[0x48, 0x83, 0xBC, 0xDF, 0x50, 0x01, 0x00, 0x00, 0x00]);
        // je +2 (允许进球)
        stub[9..11].copy_from_slice(&[0x74, 0x02]);
        // xor eax, eax (拦截进球 -> rax = 0)
        stub[11..13].copy_from_slice(&[0x31, 0xC0]);
        // 原始指令: mov r12, rax; test rax, rax
        stub[13..19].copy_from_slice(&GOAL_CHECKER_ORIG);
        // jmp hook_addr + 6 (回到 je 0x229576F)
        stub[19] = 0xE9;
        stub[20..24].copy_from_slice(&(rel_back as i32).to_le_bytes());

        // 先写洞穴代码，再写 6 字节跳转，确保多线程安全
        p.patch_code(cave_addr, &stub)?;
        let mut jmp = [0x90u8; 6];
        jmp[0] = 0xE9;
        jmp[1..5].copy_from_slice(&(rel_to_cave as i32).to_le_bytes());
        p.patch_code(hook_addr, &jmp)?;
        self.goal_hook = Some((hook_addr, cave_addr));
        Ok(())
    }

    fn remove_goal_hook(&mut self, p: &GameProcess) {
        if let Some((hook_addr, cave_addr)) = self.goal_hook.take() {
            let _ = p.patch_code(hook_addr, &GOAL_CHECKER_ORIG);
            std::thread::sleep(Duration::from_millis(5));
            let _ = p.patch_code(cave_addr, &[0u8; 24]);
        }
    }

    // ============================================================
    // 16b. 比赛内无限换人 (不限人数 & 不限窗口) + 替补席扩充至 9 人
    //      - 局内 SubSys = *(g_MatchGameplay + 0xF88), 队步长 0x39F0:
    //        +0x14CC / +0x1934 (RemainingSubs) / +0x1938 (AvailableSubs) /
    //        +0x1984 (MaxSubs) / +0x1DEC (PendingRemainingSubs) /
    //        +0x1DF0 (RemainingSubWindows) / +0x4674 (SubsUsed) / +0x467C (MaxSubsCap)
    //      - 全局消息总线 Bus_1bb9090 (0x1BB9090):
    //        edx == 0x9A -> 替补席人数 [home_bench, away_bench] (全模式通用: 生涯/开赛/锦标赛)
    //        edx == 0x9B -> TotalAvailableSubWindows (暂停换人界面总窗口数)
    // ============================================================
    pub fn unlimited_subs(&self) -> bool {
        self.unlimited_subs_flag.load(Ordering::Relaxed)
    }

    fn sync_bus_hook(&mut self, p: &GameProcess) -> Result<()> {
        let bench_val: u32 = if self.bench_9_enabled { 9 } else { 0 };
        let subs_val: u32 = if self.unlimited_subs() { 1 } else { 0 };
        let need_hook = bench_val != 0 || subs_val != 0;

        if !need_hook {
            if let Some((hook_addr, cave_addr)) = self.bus_hook.take() {
                let _ = p.patch_code(hook_addr, &BUS_HOOK_ORIG);
                std::thread::sleep(Duration::from_millis(5));
                let _ = p.write_bytes(cave_addr, &[0u8; 0x90]);
            }
            return Ok(());
        }

        if let Some((_, cave_addr)) = self.bus_hook {
            p.make_rwx(cave_addr, 0x100)?;
            p.write::<u32>(cave_addr + 0x80, bench_val)?;
            p.write::<u32>(cave_addr + 0x84, subs_val)?;
            return Ok(());
        }

        let hook_addr = p.aob_scan(BUS_HOOK_SIG).unwrap_or(p.module_base + BUS_HOOK_FALLBACK_RVA);
        let cave_addr = p.module_base + BUS_CAVE_RVA;
        let bench_flag_addr = cave_addr + 0x80;
        let subs_flag_addr = cave_addr + 0x84;
        let ret_addr = hook_addr + 5;

        let mut cur = [0u8; 5];
        p.read_bytes(hook_addr, &mut cur)?;
        let rel_to_cave = i32::try_from(cave_addr as i64 - (hook_addr as i64 + 5))
            .map_err(|_| anyhow!("Bus_1bb9090 代码洞穴超出 rel32 范围"))?;
        let mut jmp5 = [0xE9u8; 5];
        jmp5[1..5].copy_from_slice(&rel_to_cave.to_le_bytes());

        if cur != BUS_HOOK_ORIG && cur != jmp5 {
            bail!("未匹配到 Bus_1bb9090 预期指令 (前5字节={cur:02X?})");
        }

        let rel = |cur_len: usize, instr_len: usize, target: usize| -> Result<[u8; 4]> {
            let d = target as i64 - (cave_addr + cur_len + instr_len) as i64;
            Ok(i32::try_from(d)
                .map_err(|_| anyhow!("Bus_1bb9090 桩偏移超出 rel32"))?
                .to_le_bytes())
        };

        let mut c = Vec::with_capacity(0x50);
        // test r8, r8; je .orig
        c.extend_from_slice(&[0x4D, 0x85, 0xC0]);
        let jz1 = c.len();
        c.extend_from_slice(&[0x74, 0x00]);
        // cmp edx, 0x9A; jne .check_9b
        c.extend_from_slice(&[0x81, 0xFA, 0x9A, 0x00, 0x00, 0x00]);
        let jne_9b = c.len();
        c.extend_from_slice(&[0x75, 0x00]);
        // mov eax, [rip + bench_flag]; test eax, eax; je .orig
        let d_bf = rel(c.len(), 6, bench_flag_addr)?;
        c.extend_from_slice(&[0x8B, 0x05]);
        c.extend_from_slice(&d_bf);
        c.extend_from_slice(&[0x85, 0xC0]);
        let jz2 = c.len();
        c.extend_from_slice(&[0x74, 0x00]);
        // mov [r8], eax; mov [r8+4], eax; ret
        c.extend_from_slice(&[0x41, 0x89, 0x00, 0x41, 0x89, 0x40, 0x04, 0xC3]);
        // .check_9b:
        let off_9b = c.len();
        c[jne_9b + 1] = i8::try_from(off_9b as isize - (jne_9b as isize + 2)).unwrap() as u8;
        // cmp edx, 0x9B; jne .orig
        c.extend_from_slice(&[0x81, 0xFA, 0x9B, 0x00, 0x00, 0x00]);
        let jne3 = c.len();
        c.extend_from_slice(&[0x75, 0x00]);
        // cmp dword ptr [rip + subs_flag], 0; je .orig
        let d_sf = rel(c.len(), 7, subs_flag_addr)?;
        c.extend_from_slice(&[0x83, 0x3D]);
        c.extend_from_slice(&d_sf);
        c.push(0x00);
        let jz4 = c.len();
        c.extend_from_slice(&[0x74, 0x00]);
        // mov dword ptr [r8], 99; ret
        c.extend_from_slice(&[0x41, 0xC7, 0x00, 0x63, 0x00, 0x00, 0x00, 0xC3]);
        // .orig:
        let off_orig = c.len();
        for jp in [jz1, jz2, jne3, jz4] {
            c[jp + 1] = i8::try_from(off_orig as isize - (jp as isize + 2)).unwrap() as u8;
        }
        c.extend_from_slice(&BUS_HOOK_ORIG);
        let d_ret = rel(c.len(), 5, ret_addr)?;
        c.push(0xE9);
        c.extend_from_slice(&d_ret);

        p.make_rwx(cave_addr, 0x100)?;
        p.write_bytes(cave_addr, &c)?;
        p.write::<u32>(bench_flag_addr, bench_val)?;
        p.write::<u32>(subs_flag_addr, subs_val)?;
        if cur == BUS_HOOK_ORIG {
            p.patch_code(hook_addr, &jmp5)?;
        }
        self.bus_hook = Some((hook_addr, cave_addr));
        Ok(())
    }

    pub fn set_unlimited_subs(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        self.unlimited_subs_flag.store(on, Ordering::Relaxed);
        self.sync_bus_hook(&p)?;
        if on {
            self.ensure_worker()?;
            let mode = self.team_mode.lock().clone();
            let applied =
                apply_unlimited_subs_tick(&p, self.gameplay_ptr_addr, &self.cfg.stamina, &mode, &self.sub_backup)
                    .is_ok();
            Ok(if applied {
                "无限换人已开启：我方剩余换人次数与换人窗口已锁定充足（不限 5 人与 3 次窗口）".into()
            } else {
                "无限换人已预开启：进入比赛后自动生效（不限 5 人与 3 次窗口）".into()
            })
        } else {
            restore_sub_backup(&p, &self.sub_backup);
            Ok("无限换人已关闭并恢复默认换人限制".into())
        }
    }

    pub fn set_bench_9(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        self.bench_9_enabled = on;
        self.sync_bus_hook(&p)?;
        if on {
            Ok("替补席扩充至 9 人已开启（生涯/开赛/锦标赛通用：开赛前重新进入球队管理/阵容页即可看到 9 个替补位并带入比赛）".into())
        } else {
            Ok("替补席人数上限已恢复赛事默认设置".into())
        }
    }

    // ============================================================
    // 16c. 生涯模式去掉转会/签约限制 (任意球队可签自由传奇/球星/租借)
    //      仅对玩家执教的球队 (buyer_team == UserTeamId) 生效，保留 CPU 真实转会逻辑，
    //      且保留同队/退役/已有预签等防坏档保护。
    //      覆盖:
    //      - EvaluateCanBuy (0x7F03C08): 覆盖买人 & 签自由球员全部限制
    //        (不愿加盟/联赛级别太低/严格转会/一人一城/核心不卖/阵容不足/死敌/怨恨/刚加盟/预算LOB限制)
    //      - EvalPreContract (0x7F03883): 覆盖预签合同/交换/委托谈判校验
    //      - EvaluateCanLoan (0x7F03A61 & 0x7F03AD3): 覆盖租借限制 (保留自由球员不可租借校验)
    //      - ComputeWillingness (0x7F00582): 玩家执教球队作为目标下家时球员加盟意愿强制 100%
    //      - CanBuyPlayer (0x7EF77C5 & 0x7EF77E3): 绕过生涯挑战限制与谈判屏蔽冷却
    //      - LOBEvaluator::Evaluate (0x7EF8BB8): 玩家执教球队作为买方时球员兴趣强制覆盖为 1000 (极高 / VeryHigh)，
    //        彻底消除转会中心「球员兴趣：极低」、竞争报价优先级最高且谈判 1~2 天即回复
    // ============================================================
    pub fn set_unlock_transfers(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            if let Some(st) = self.transfer_unlock.take() {
                for (addr, orig) in st.patches.into_iter().rev() {
                    let _ = p.patch_code(addr, &orig);
                }
                std::thread::sleep(Duration::from_millis(5));
                let _ = p.write_bytes(st.cave_addr, &[0u8; 0xC0]);
            }
            self.unlock_transfers_enabled = false;
            return Ok("已关闭转会/签约无限制并完全恢复游戏默认规则".into());
        }

        if let Some(ref mut st) = self.transfer_unlock {
            // 兼容从旧版热升级：若旧版 Hook 已开启但尚未写入 LOBEvaluator 兴趣补丁，自动补齐
            let lob_addr = p
                .aob_scan(LOB_INTEREST_SIG)
                .map(|h| h + 8)
                .unwrap_or(p.module_base + LOB_INTEREST_FALLBACK_RVA);
            let mut cur_lob = [0u8; 10];
            if p.read_bytes(lob_addr, &mut cur_lob).is_ok() && cur_lob == LOB_INTEREST_ORIG {
                p.patch_code(lob_addr, &LOB_INTEREST_PATCH)?;
                st.patches.push((lob_addr, LOB_INTEREST_ORIG.to_vec()));
            }
            self.unlock_transfers_enabled = true;
            return Ok("转会/签约无限制 + 球员兴趣极高已处于开启状态".into());
        }

        let cave_base = p.module_base + TRANSFER_CAVE_RVA;
        let buy_addr = p
            .aob_scan(EVAL_BUY_SIG)
            .map(|h| h + 3)
            .unwrap_or(p.module_base + EVAL_BUY_FALLBACK_RVA);
        let pre_addr = p
            .aob_scan(EVAL_PRE_SIG)
            .map(|h| h + 3)
            .unwrap_or(p.module_base + EVAL_PRE_FALLBACK_RVA);
        let loan_top_addr = p
            .aob_scan(EVAL_LOAN_TOP_SIG)
            .map(|h| h + 3)
            .unwrap_or(p.module_base + EVAL_LOAN_TOP_FALLBACK_RVA);
        let loan_body_addr = p
            .aob_scan(EVAL_LOAN_BODY_SIG)
            .unwrap_or(p.module_base + EVAL_LOAN_BODY_FALLBACK_RVA);
        let will_addr = p
            .aob_scan(WILLING_SIG)
            .map(|h| h + 3)
            .unwrap_or(p.module_base + WILLING_FALLBACK_RVA);
        let chal_addr = p
            .aob_scan(CANBUY_CHAL_SIG)
            .map(|h| h + 5)
            .unwrap_or(p.module_base + CANBUY_CHAL_FALLBACK_RVA);
        let blk_addr = chal_addr + 0x1E;
        let lob_addr = p
            .aob_scan(LOB_INTEREST_SIG)
            .map(|h| h + 8)
            .unwrap_or(p.module_base + LOB_INTEREST_FALLBACK_RVA);

        // 校验原始字节，避免版本不匹配误改
        let check_orig = |addr: usize, expected: &[u8], name: &str| -> Result<()> {
            let mut cur = vec![0u8; expected.len()];
            p.read_bytes(addr, &mut cur)?;
            if cur != expected {
                bail!("转会解锁点 {name} ({addr:#X}) 字节不匹配: {cur:02X?}");
            }
            Ok(())
        };
        check_orig(buy_addr, &EVAL_BUY_ORIG, "EvaluateCanBuy")?;
        check_orig(pre_addr, &EVAL_PRE_ORIG, "EvalPreContract")?;
        check_orig(loan_top_addr, &EVAL_LOAN_TOP_ORIG, "EvaluateCanLoan.top")?;
        check_orig(loan_body_addr, &EVAL_LOAN_BODY_ORIG, "EvaluateCanLoan.body")?;
        check_orig(will_addr, &WILLING_ORIG, "ComputeWillingness")?;
        check_orig(chal_addr, &CANBUY_CHAL_ORIG, "CanBuy.Challenge")?;
        check_orig(blk_addr, &CANBUY_BLK_ORIG, "CanBuy.TransferBlock")?;
        check_orig(lob_addr, &LOB_INTEREST_ORIG, "LOBEvaluator.PlayerInterest")?;

        let rel32 = |from_end: usize, target: usize| -> Result<[u8; 4]> {
            let d = target as i64 - from_end as i64;
            Ok(i32::try_from(d)
                .map_err(|_| anyhow!("转会解锁代码洞穴偏移超出 rel32 范围"))?
                .to_le_bytes())
        };

        let mut cave = [0x90u8; 0xC0];

        // 1) Cave+0x00: EvaluateCanBuy (0x7F03C08) -> 玩家买人/签自由球员直接放行
        {
            let base = cave_base;
            let mut c = Vec::with_capacity(20);
            c.extend_from_slice(&EVAL_BUY_ORIG); // mov rdx, r14; mov r13d, eax
            c.extend_from_slice(&[0x39, 0xC5]); // cmp ebp, eax (buyer == user?)
            c.extend_from_slice(&[0x75, 0x05]); // jne .cpu
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, buy_addr + 0x266)?); // -> 0x7F03E6E (allowed)
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, buy_addr + 6)?); // -> 0x7F03C0E (CPU orig)
            cave[0x00..c.len()].copy_from_slice(&c);
        }

        // 2) Cave+0x20: EvalPreContract (0x7F03883) -> 玩家预签/交换/委托校验直接放行
        {
            let base = cave_base + 0x20;
            let mut c = Vec::with_capacity(20);
            c.extend_from_slice(&EVAL_PRE_ORIG); // mov rdx, rbx; mov r14d, eax
            c.extend_from_slice(&[0x39, 0xC6]); // cmp esi, eax (buyer == user?)
            c.extend_from_slice(&[0x75, 0x05]); // jne .cpu
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, pre_addr + 0x18D)?); // -> 0x7F03A10 (allowed)
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, pre_addr + 6)?); // -> 0x7F03889 (CPU orig)
            cave[0x20..0x20 + c.len()].copy_from_slice(&c);
        }

        // 3) Cave+0x40: EvaluateCanLoan.top (0x7F03A61) -> 玩家租借跳过严格转会设置检查
        {
            let base = cave_base + 0x40;
            let mut c = Vec::with_capacity(32);
            c.extend_from_slice(&[0x8B, 0xE8]); // mov ebp, eax
            c.extend_from_slice(&[0x39, 0xC6]); // cmp esi, eax (buyer == user?)
            c.extend_from_slice(&[0x75, 0x05]); // jne .orig
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, loan_top_addr + 0x40)?); // -> 0x7F03AA1 (skip strict)
            // .orig:
            c.extend_from_slice(&[0x3B, 0x47, 0x58]); // cmp eax, [rdi+0x58]
            c.extend_from_slice(&[0x74, 0x09]); // je .run_strict
            c.extend_from_slice(&[0x3B, 0xC6]); // cmp eax, esi
            c.extend_from_slice(&[0x74, 0x05]); // je .run_strict
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, loan_top_addr + 0x40)?); // -> 0x7F03AA1
            // .run_strict:
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, loan_top_addr + 11)?); // -> 0x7F03A6C
            cave[0x40..0x40 + c.len()].copy_from_slice(&c);
        }

        // 4) Cave+0x60: EvaluateCanLoan.body (0x7F03AD3) -> 玩家租借直接放行
        {
            let base = cave_base + 0x60;
            let mut c = Vec::with_capacity(16);
            c.extend_from_slice(&[0x39, 0xEE]); // cmp esi, ebp (buyer == user?)
            c.extend_from_slice(&[0x75, 0x05]); // jne .cpu
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, loan_body_addr + 0xA8)?); // -> 0x7F03B7B (allowed)
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, loan_body_addr + 0x1C)?); // -> 0x7F03AEF (CPU orig)
            cave[0x60..0x60 + c.len()].copy_from_slice(&c);
        }

        // 5) Cave+0x80: ComputeWillingness (0x7F00582) -> 玩家球队目标下家意愿强制 100
        {
            let base = cave_base + 0x80;
            let mut c = Vec::with_capacity(32);
            c.extend_from_slice(&[0x39, 0xC7]); // cmp edi, eax (to_team == user?)
            c.extend_from_slice(&[0x75, 0x0A]); // jne .orig
            c.extend_from_slice(&[0xB8, 0x64, 0x00, 0x00, 0x00]); // mov eax, 100
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, will_addr + 0xCE)?); // -> 0x7F00650 (epilogue)
            // .orig:
            c.extend_from_slice(&WILLING_ORIG);
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, will_addr + 9)?); // -> 0x7F0058B
            cave[0x80..0x80 + c.len()].copy_from_slice(&c);
        }

        // 先写入代码洞穴，再逐个写入入口跳转，确保多线程安全
        p.make_rwx(cave_base, 0x100)?;
        p.write_bytes(cave_base, &cave)?;

        let make_jmp = |addr: usize, target: usize, len: usize| -> Result<Vec<u8>> {
            let mut buf = vec![0x90u8; len];
            buf[0] = 0xE9;
            buf[1..5].copy_from_slice(&rel32(addr + 5, target)?);
            Ok(buf)
        };

        let plan: Vec<(usize, Vec<u8>, Vec<u8>)> = vec![
            (buy_addr, EVAL_BUY_ORIG.to_vec(), make_jmp(buy_addr, cave_base, 6)?),
            (pre_addr, EVAL_PRE_ORIG.to_vec(), make_jmp(pre_addr, cave_base + 0x20, 6)?),
            (loan_top_addr, EVAL_LOAN_TOP_ORIG.to_vec(), make_jmp(loan_top_addr, cave_base + 0x40, 11)?),
            (loan_body_addr, EVAL_LOAN_BODY_ORIG.to_vec(), make_jmp(loan_body_addr, cave_base + 0x60, 8)?),
            (will_addr, WILLING_ORIG.to_vec(), make_jmp(will_addr, cave_base + 0x80, 9)?),
            (chal_addr, CANBUY_CHAL_ORIG.to_vec(), vec![0xEB, 0x0A]),
            (blk_addr, CANBUY_BLK_ORIG.to_vec(), vec![0xEB, 0x09]),
            (lob_addr, LOB_INTEREST_ORIG.to_vec(), LOB_INTEREST_PATCH.to_vec()),
        ];

        let mut applied: Vec<(usize, Vec<u8>)> = Vec::with_capacity(plan.len());
        for (addr, orig, patch) in plan {
            if let Err(e) = p.patch_code(addr, &patch) {
                for (ra, ro) in applied.into_iter().rev() {
                    let _ = p.patch_code(ra, &ro);
                }
                return Err(e);
            }
            applied.push((addr, orig));
        }

        self.transfer_unlock = Some(TransferUnlockState { cave_addr: cave_base, patches: applied });
        self.unlock_transfers_enabled = true;
        Ok("转会/签约无限制 + 球员兴趣极高已开启！已绕过「不愿加盟 / 联赛级别过低 / 严格转会 / 一人一城 / 死敌 / 核心不卖 / 刚加盟 / 挑战限制 / 屏蔽谈判」等全部限制，且全球员对我方俱乐部兴趣强制拉满为「极高」(仅对玩家球队生效，重进转会中心即可刷新显示，关闭可一键还原)".into())
    }

    // ============================================================
    // 16d. 生涯模式扩充球队人数上限 (52 -> 200) + 52人固定缓存防越界保护
    //      - 实时改写当前存档 CareerConfig (hub[0x32]+0x58, DEFAULTS/MAX_SQUAD_SIZE) = 200
    //        同步解除 CheckSquadFull (0x7EF8374)、TrimExcessPlayers (0x7C389B0)、GetMaxSquadSize (0x7FB9964)
    //      - Hook CareerConfig 加载点 (0x7BD5617): 重新读档或新开档也自动保持 200
    //      - Hook GetTeamPlayerAt (0x7B65929): 索引 >= 52 时自动回退动态 TeamContainer，防止读取 52 人排序缓存越界
    // ============================================================
    pub fn set_expand_squad_cap(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            if let Some(st) = self.squad_cap_state.take() {
                for (addr, orig) in st.patches.into_iter().rev() {
                    let _ = p.patch_code(addr, &orig);
                }
                std::thread::sleep(Duration::from_millis(5));
                let _ = p.write_bytes(st.cave_addr, &[0u8; 0x50]);
            }
            let live = set_live_career_max_squad_size(&p, 52);
            self.squad_cap_expanded = false;
            return Ok(match live {
                Some(_) => "已关闭球队人数上限扩充，恢复默认 52 人上限".into(),
                None => "已关闭球队人数上限扩充并还原默认规则".into(),
            });
        }

        const EXPANDED_MAX_SQUAD: i32 = 200;
        if self.squad_cap_state.is_some() {
            let _ = set_live_career_max_squad_size(&p, EXPANDED_MAX_SQUAD);
            self.squad_cap_expanded = true;
            return Ok("球队人数上限扩充 (52 → 200) 已处于开启状态".into());
        }

        let cave_base = p.module_base + SQUAD_CAP_CAVE_RVA;
        let loader_addr = p
            .aob_scan(SQUAD_CAP_LOADER_SIG)
            .map(|h| h + 12)
            .unwrap_or(p.module_base + SQUAD_CAP_LOADER_FALLBACK_RVA);
        let player_at_addr = p
            .aob_scan(TEAM_PLAYER_AT_SIG)
            .map(|h| h + 5)
            .unwrap_or(p.module_base + TEAM_PLAYER_AT_FALLBACK_RVA);

        let check_orig = |addr: usize, expected: &[u8], name: &str| -> Result<()> {
            let mut cur = vec![0u8; expected.len()];
            p.read_bytes(addr, &mut cur)?;
            if cur != expected {
                bail!("球队人数上限 Hook 点 {name} ({addr:#X}) 字节不匹配: {cur:02X?}");
            }
            Ok(())
        };
        check_orig(loader_addr, &SQUAD_CAP_LOADER_ORIG, "CareerConfig.MAX_SQUAD_SIZE")?;
        check_orig(player_at_addr, &TEAM_PLAYER_AT_ORIG, "GetTeamPlayerAt")?;

        let rel32 = |from_end: usize, target: usize| -> Result<[u8; 4]> {
            let d = target as i64 - from_end as i64;
            Ok(i32::try_from(d)
                .map_err(|_| anyhow!("球队人数上限代码洞穴偏移超出 rel32 范围"))?
                .to_le_bytes())
        };

        let mut cave = [0x90u8; 0x50];

        // 1) Cave+0x00: CareerConfig 加载时强制写入 MAX_SQUAD_SIZE = 200
        {
            let base = cave_base;
            let mut c = Vec::with_capacity(16);
            c.extend_from_slice(&[0xC7, 0x47, 0x58]); // mov dword ptr [rdi+0x58], imm32
            c.extend_from_slice(&EXPANDED_MAX_SQUAD.to_le_bytes());
            c.extend_from_slice(&[0x48, 0x8B, 0xCB]); // mov rcx, rbx
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, loader_addr + 6)?); // -> 0x7BD561D
            cave[0x00..c.len()].copy_from_slice(&c);
        }

        // 2) Cave+0x20: GetTeamPlayerAt (0x7B65929) 越界保护 — 索引 >= 52 自动改走动态容器
        {
            let base = cave_base + 0x20;
            let mut c = Vec::with_capacity(24);
            c.extend_from_slice(&[0x84, 0xC0]); // test al, al
            c.extend_from_slice(&[0x74, 0x0E]); // je .dynamic (+14 -> +18)
            c.extend_from_slice(&[0x83, 0xFF, 0x34]); // cmp edi, 52
            c.extend_from_slice(&[0x73, 0x09]); // jae .dynamic (+9 -> +18)
            c.extend_from_slice(&[0x44, 0x8D, 0x4B, 0xFF]); // lea r9d, [rbx-1]
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, player_at_addr + 8)?); // -> 0x7B65931
            // .dynamic (+18):
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, player_at_addr + 0x21)?); // -> 0x7B6594A
            cave[0x20..0x20 + c.len()].copy_from_slice(&c);
        }

        p.make_rwx(cave_base, 0x80)?;
        p.write_bytes(cave_base, &cave)?;

        let make_jmp = |addr: usize, target: usize, len: usize| -> Result<Vec<u8>> {
            let mut buf = vec![0x90u8; len];
            buf[0] = 0xE9;
            buf[1..5].copy_from_slice(&rel32(addr + 5, target)?);
            Ok(buf)
        };

        let plan = vec![
            (loader_addr, SQUAD_CAP_LOADER_ORIG.to_vec(), make_jmp(loader_addr, cave_base, 6)?),
            (player_at_addr, TEAM_PLAYER_AT_ORIG.to_vec(), make_jmp(player_at_addr, cave_base + 0x20, 8)?),
        ];
        let mut applied: Vec<(usize, Vec<u8>)> = Vec::with_capacity(plan.len());
        for (addr, orig, patch) in plan {
            if let Err(e) = p.patch_code(addr, &patch) {
                for (ra, ro) in applied.into_iter().rev() {
                    let _ = p.patch_code(ra, &ro);
                }
                return Err(e);
            }
            applied.push((addr, orig));
        }

        let live = set_live_career_max_squad_size(&p, EXPANDED_MAX_SQUAD);
        self.squad_cap_state = Some(TransferUnlockState { cave_addr: cave_base, patches: applied });
        self.squad_cap_expanded = true;
        let live_note = match live {
            Some(old) => format!("当前存档已即时生效 ({old} → {EXPANDED_MAX_SQUAD})"),
            None => format!("已预开启，载入生涯存档后自动生效 (→ {EXPANDED_MAX_SQUAD})"),
        };
        Ok(format!(
            "球队人数上限已扩充至 {EXPANDED_MAX_SQUAD} 人（{live_note}，已加防越界保护！提示：游戏排兵布阵表 cm_teamsheets 引擎硬上限为 52 格，超出 52 人的球员会完整保留在俱乐部阵容中心，若想全部上场可先解约/卖掉原队低能球员腾出 52 格）"
        ))
    }

    // ============================================================
    // 16e. 生涯模式雇佣教练不限数量 (教练槽位扩至 99 + 绕过 HireCoach 上限拦截)
    // ============================================================
    pub fn set_unlimited_coach_slots(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            if let Some((st, old_live)) = self.coach_slots_state.take() {
                for (addr, orig) in st.patches.into_iter().rev() {
                    let _ = p.patch_code(addr, &orig);
                }
                std::thread::sleep(Duration::from_millis(5));
                let _ = p.write_bytes(st.cave_addr, &[0u8; 0x40]);
                if let Some((om, oc)) = old_live {
                    let _ = set_live_coach_slots(&p, om, oc);
                }
            }
            self.unlimited_coach_slots = false;
            return Ok("已关闭雇佣教练不限数量，恢复默认教练槽位上限".into());
        }

        const MAX_SLOTS: i32 = 99;
        if self.coach_slots_state.is_some() {
            let _ = set_live_coach_slots(&p, MAX_SLOTS, MAX_SLOTS);
            self.unlimited_coach_slots = true;
            return Ok("雇佣教练不限数量 (99 槽位) 已处于开启状态".into());
        }

        let cave_base = p.module_base + COACH_SLOTS_CAVE_RVA;
        let hire_addr = p
            .aob_scan(COACH_HIRE_CHK_SIG)
            .map(|h| h + 6)
            .unwrap_or(p.module_base + COACH_HIRE_CHK_FALLBACK_RVA);
        let calc_addr = p
            .aob_scan(COACH_CALC_SIG)
            .map(|h| h + 14)
            .unwrap_or(p.module_base + COACH_CALC_FALLBACK_RVA);
        let load_addr = p
            .aob_scan(COACH_MAX_LOAD_SIG)
            .map(|h| h + 28)
            .unwrap_or(p.module_base + COACH_MAX_LOAD_FALLBACK_RVA);

        let check_orig = |addr: usize, expected: &[u8], name: &str| -> Result<()> {
            let mut cur = vec![0u8; expected.len()];
            p.read_bytes(addr, &mut cur)?;
            if cur != expected {
                bail!("教练槽位 Hook 点 {name} ({addr:#X}) 字节不匹配: {cur:02X?}");
            }
            Ok(())
        };
        check_orig(hire_addr, &COACH_HIRE_CHK_ORIG, "HireCoach.SlotCheck")?;
        check_orig(calc_addr, &COACH_CALC_ORIG, "CalculateCoachSlots")?;
        check_orig(load_addr, &COACH_MAX_LOAD_ORIG, "COACHES/MAX_COACH_SLOTS")?;

        let rel32 = |from_end: usize, target: usize| -> Result<[u8; 4]> {
            let d = target as i64 - from_end as i64;
            Ok(i32::try_from(d)
                .map_err(|_| anyhow!("教练槽位洞穴偏移超出 rel32 范围"))?
                .to_le_bytes())
        };

        let mut cave = [0x90u8; 0x40];
        // Cave+0x00: CalculateCoachSlots epilogue -> mov eax, 99; mov rbx, [rsp+0x30]; jmp +5
        {
            let base = cave_base;
            let mut c = Vec::with_capacity(16);
            c.push(0xB8);
            c.extend_from_slice(&MAX_SLOTS.to_le_bytes());
            c.extend_from_slice(&COACH_CALC_ORIG);
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, calc_addr + 5)?);
            cave[0x00..c.len()].copy_from_slice(&c);
        }
        // Cave+0x20: COACHES/MAX_COACH_SLOTS loader -> mov dword ptr [rbp+0x1d8], 99; jmp +6
        {
            let base = cave_base + 0x20;
            let mut c = Vec::with_capacity(16);
            c.extend_from_slice(&[0xC7, 0x85, 0xD8, 0x01, 0x00, 0x00]);
            c.extend_from_slice(&MAX_SLOTS.to_le_bytes());
            c.push(0xE9);
            c.extend_from_slice(&rel32(base + c.len() + 4, load_addr + 6)?);
            cave[0x20..0x20 + c.len()].copy_from_slice(&c);
        }

        p.make_rwx(cave_base, 0x80)?;
        p.write_bytes(cave_base, &cave)?;

        let make_jmp = |addr: usize, target: usize, len: usize| -> Result<Vec<u8>> {
            let mut buf = vec![0x90u8; len];
            buf[0] = 0xE9;
            buf[1..5].copy_from_slice(&rel32(addr + 5, target)?);
            Ok(buf)
        };

        let plan = vec![
            (hire_addr, COACH_HIRE_CHK_ORIG.to_vec(), vec![0x90u8; 6]),
            (calc_addr, COACH_CALC_ORIG.to_vec(), make_jmp(calc_addr, cave_base, 5)?),
            (load_addr, COACH_MAX_LOAD_ORIG.to_vec(), make_jmp(load_addr, cave_base + 0x20, 6)?),
        ];
        let mut applied: Vec<(usize, Vec<u8>)> = Vec::with_capacity(plan.len());
        for (addr, orig, patch) in plan {
            if let Err(e) = p.patch_code(addr, &patch) {
                for (ra, ro) in applied.into_iter().rev() {
                    let _ = p.patch_code(ra, &ro);
                }
                return Err(e);
            }
            applied.push((addr, orig));
        }

        let old_live = set_live_coach_slots(&p, MAX_SLOTS, MAX_SLOTS);
        self.coach_slots_state = Some((TransferUnlockState { cave_addr: cave_base, patches: applied }, old_live));
        self.unlimited_coach_slots = true;
        let note = match old_live {
            Some((om, oc)) => format!("当前存档教练槽位已即时扩充 ({oc}/{om} → {MAX_SLOTS})"),
            None => format!("已预开启，载入生涯存档后自动解锁 {MAX_SLOTS} 教练槽位"),
        };
        Ok(format!("雇佣教练不限数量已开启！{note}，重进教练管理页即可无限雇佣"))
    }

    // ============================================================
    // 16f. 生涯模式教练市场全员 5★ 能力 (即时升级现存市场 + Hook 新生成教练)
    // ============================================================
    pub fn set_coach_market_5star(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            if let Some(st) = self.coach_5star_state.take() {
                for (addr, orig) in st.patches.into_iter().rev() {
                    let _ = p.patch_code(addr, &orig);
                }
                std::thread::sleep(Duration::from_millis(5));
                let _ = p.write_bytes(st.cave_addr, &[0u8; 0x40]);
            }
            self.coach_market_5star = false;
            return Ok("已关闭教练市场全员 5★（后续新刷出的教练将恢复原版随机星级）".into());
        }

        if self.coach_5star_state.is_some() {
            let n = upgrade_live_coach_market_5star(&p).unwrap_or(0);
            self.coach_market_5star = true;
            return Ok(format!("教练市场全员 5★ 已生效（已重新将当前市场 {n} 名教练设为 4 部门全 5★ + 战术专家）"));
        }

        let cave_base = p.module_base + COACH_5STAR_CAVE_RVA;
        let gen_addr = p
            .aob_scan(COACH_GEN_SIG)
            .unwrap_or(p.module_base + COACH_GEN_FALLBACK_RVA);

        let mut cur = [0u8; 7];
        p.read_bytes(gen_addr, &mut cur)?;
        if cur != COACH_GEN_ORIG {
            bail!("教练生成 Hook 点 GenerateMarketCoach ({gen_addr:#X}) 字节不匹配: {cur:02X?}");
        }

        let rel32 = |from_end: usize, target: usize| -> Result<[u8; 4]> {
            let d = target as i64 - from_end as i64;
            Ok(i32::try_from(d)
                .map_err(|_| anyhow!("5星教练洞穴偏移超出 rel32 范围"))?
                .to_le_bytes())
        };

        // Cave @ 0x8C3_6A40: 4部门全 5★ + 战术理解度专家(3) + 经验99 + 原始指令
        let mut c = Vec::with_capacity(0x40);
        c.extend_from_slice(&[0xC7, 0x46, 0x70, 0x05, 0x00, 0x00, 0x00]); // mov dword ptr [rsi+0x70], 5
        c.extend_from_slice(&[0xC7, 0x46, 0x74, 0x05, 0x00, 0x00, 0x00]); // mov dword ptr [rsi+0x74], 5
        c.extend_from_slice(&[0xC7, 0x46, 0x78, 0x05, 0x00, 0x00, 0x00]); // mov dword ptr [rsi+0x78], 5
        c.extend_from_slice(&[0xC7, 0x46, 0x7C, 0x05, 0x00, 0x00, 0x00]); // mov dword ptr [rsi+0x7C], 5
        c.extend_from_slice(&[0x48, 0x8B, 0x46, 0x50]); // mov rax, [rsi+0x50]
        c.extend_from_slice(&[0x48, 0x3B, 0x46, 0x58]); // cmp rax, [rsi+0x58]
        c.extend_from_slice(&[0x74, 0x08]); // je .done
        c.extend_from_slice(&[0xC6, 0x40, 0x01, 0x03]); // mov byte ptr [rax+1], 3 (Expert)
        c.extend_from_slice(&[0xC6, 0x40, 0x03, 0x63]); // mov byte ptr [rax+3], 99 (XP)
        // .done:
        c.extend_from_slice(&COACH_GEN_ORIG); // mov rcx, [rbp+0xA0]
        c.push(0xE9);
        c.extend_from_slice(&rel32(cave_base + c.len() + 4, gen_addr + 7)?);

        p.make_rwx(cave_base, 0x60)?;
        p.write_bytes(cave_base, &c)?;

        let mut jmp = [0x90u8; 7];
        jmp[0] = 0xE9;
        jmp[1..5].copy_from_slice(&rel32(gen_addr + 5, cave_base)?);
        p.patch_code(gen_addr, &jmp)?;

        let upgraded = upgrade_live_coach_market_5star(&p);
        self.coach_5star_state = Some(TransferUnlockState {
            cave_addr: cave_base,
            patches: vec![(gen_addr, COACH_GEN_ORIG.to_vec())],
        });
        self.coach_market_5star = true;
        let note = match upgraded {
            Some(n) => format!("当前教练市场 {n} 名待雇佣教练已全部升级为 4 部门 5★ + 战术专家"),
            None => "已预开启，载入生涯后教练市场新刷出的教练自动全 5★".into(),
        };
        Ok(format!("教练市场全员 5★ 已开启！{note}（后续市场刷新出来的教练也自动全 5★）"))
    }

    // ============================================================
    // 16g. 生涯模式转会名单 / 全球员瞬间探查完毕 (免等待直接谈判签约)
    //      - ComputeKnowledgeLevel (0x7EA6DDE): 强制进度 1.0 + 全部 34 项属性理解度 = 7 (100% 完全探查)
    //      - GetPlayerScoutReport (0x7EA973B): 跳过旧未探查缓存，已加入转会名单的球员立刻显示全部精确属性/总评/身价/周薪
    //      - GetPlayerKnowledge (0x7EAD5ED): 直接返回 7 (完全探查)，免去「进一步探查」等待，可直接谈判签约
    // ============================================================
    pub fn set_instant_scout(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            if let Some(st) = self.instant_scout_state.take() {
                for (addr, orig) in st.patches.into_iter().rev() {
                    let _ = p.patch_code(addr, &orig);
                }
                std::thread::sleep(Duration::from_millis(5));
                let _ = p.write_bytes(st.cave_addr, &[0u8; 0x30]);
            }
            self.instant_scout_enabled = false;
            return Ok("已关闭全员瞬间探查，恢复默认球探探查机制".into());
        }

        if self.instant_scout_state.is_some() {
            self.instant_scout_enabled = true;
            return Ok("转会名单/全球员瞬间探查已处于开启状态".into());
        }

        let cave_base = p.module_base + INSTANT_SCOUT_CAVE_RVA;
        let know_addr = p
            .aob_scan(SCOUT_KNOW_SIG)
            .map(|h| h + 11)
            .unwrap_or(p.module_base + SCOUT_KNOW_FALLBACK_RVA);
        let cache_addr = p
            .aob_scan(SCOUT_CACHE_SIG)
            .map(|h| h + 11)
            .unwrap_or(p.module_base + SCOUT_CACHE_FALLBACK_RVA);
        let getk_addr = p
            .aob_scan(SCOUT_GETK_SIG)
            .map(|h| h + 7)
            .unwrap_or(p.module_base + SCOUT_GETK_FALLBACK_RVA);

        let check_orig = |addr: usize, expected: &[u8], name: &str| -> Result<()> {
            let mut cur = vec![0u8; expected.len()];
            p.read_bytes(addr, &mut cur)?;
            if cur != expected {
                bail!("瞬间探查 Hook 点 {name} ({addr:#X}) 字节不匹配: {cur:02X?}");
            }
            Ok(())
        };
        check_orig(know_addr, &SCOUT_KNOW_ORIG, "ComputeKnowledgeLevel")?;
        check_orig(cache_addr, &SCOUT_CACHE_ORIG, "GetPlayerScoutReport.Cache")?;
        check_orig(getk_addr, &SCOUT_GETK_ORIG, "GetPlayerKnowledge")?;

        let rel32 = |from_end: usize, target: usize| -> Result<[u8; 4]> {
            let d = target as i64 - from_end as i64;
            Ok(i32::try_from(d)
                .map_err(|_| anyhow!("瞬间探查洞穴偏移超出 rel32 范围"))?
                .to_le_bytes())
        };

        // Cave @ 0x8C3_6A90: [rbx+0x28]=1.0f, [rbx+0x2c]=1.0f, jmp 0x7EA6E86 (know_addr + 0xA8)
        let mut c = Vec::with_capacity(20);
        c.extend_from_slice(&[0xC5, 0xFA, 0x11, 0x5B, 0x28]); // vmovss [rbx+0x28], xmm3
        c.extend_from_slice(&[0xC5, 0xFA, 0x11, 0x5B, 0x2C]); // vmovss [rbx+0x2c], xmm3
        c.push(0xE9);
        c.extend_from_slice(&rel32(cave_base + c.len() + 4, know_addr + 0xA8)?);

        p.make_rwx(cave_base, 0x40)?;
        p.write_bytes(cave_base, &c)?;

        let mut jmp_know = [0xE9u8; 5];
        jmp_know[1..5].copy_from_slice(&rel32(know_addr + 5, cave_base)?);

        let plan = vec![
            (know_addr, SCOUT_KNOW_ORIG.to_vec(), jmp_know.to_vec()),
            (cache_addr, SCOUT_CACHE_ORIG.to_vec(), vec![0xEB, 0x2F]),
            (getk_addr, SCOUT_GETK_ORIG.to_vec(), vec![0xE9, 0x23, 0x01, 0x00, 0x00, 0x90]),
        ];
        let mut applied: Vec<(usize, Vec<u8>)> = Vec::with_capacity(plan.len());
        for (addr, orig, patch) in plan {
            if let Err(e) = p.patch_code(addr, &patch) {
                for (ra, ro) in applied.into_iter().rev() {
                    let _ = p.patch_code(ra, &ro);
                }
                return Err(e);
            }
            applied.push((addr, orig));
        }

        self.instant_scout_state = Some(TransferUnlockState { cave_addr: cave_base, patches: applied });
        self.instant_scout_enabled = true;
        Ok("全球员/转会名单瞬间探查完毕已开启！所有已添加或新添加到转会候选名单的球员立刻显示 100% 精确总评、34 项能力、身价与周薪，无需等待球探报告即可直接谈判签约".into())
    }

    // ============================================================
    // 16g2. 生涯模式随时续约合同（无视「目前无意进行合同谈判」/ 180 天续约冷却 / 谈判失败冷却）
    //       - CanRenegotiateContract  (0x7ECAF90): 直接返回 0 (允许谈判)，跳过无意谈判(7)/刚刚续约(1)/请求离队(6)全部拦截
    //       - IsContractRenewalAllowed(0x7EDD5CC): 直接返回 true，绕过 mContractRenewalAllowedPlayers 白名单限制
    //       - PlayerStatus bit 0x80   (0x7F2F2DF) & bit 0x100 (0x7F2F442): 不再标记近期续约/谈判冷却拦截位
    // ============================================================
    pub fn set_unlock_contract_renewal(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            if let Some(st) = self.contract_renewal_state.take() {
                for (addr, orig) in st.patches.into_iter().rev() {
                    let _ = p.patch_code(addr, &orig);
                }
            }
            self.unlock_contract_renewal_enabled = false;
            return Ok("已关闭「随时续约合同」，恢复原版合同谈判冷却与意愿限制".into());
        }

        if self.contract_renewal_state.is_none() {
            let plan: &[(usize, &[u8], &[u8], &str)] = &[
                (CONTRACT_CAN_RENEG_RVA, &CONTRACT_CAN_RENEG_ORIG, &CONTRACT_CAN_RENEG_PATCH, "CanRenegotiateContract"),
                (CONTRACT_ALLOWED_RVA, &CONTRACT_ALLOWED_ORIG, &CONTRACT_ALLOWED_PATCH, "IsContractRenewalAllowed"),
                (CONTRACT_FLAG80_RVA, &CONTRACT_FLAG80_ORIG, &NOP_7, "StatusFlagRecentlyNegotiated"),
                (CONTRACT_FLAG100_RVA, &CONTRACT_FLAG100_ORIG, &NOP_7, "StatusFlagNegotiationCooldown"),
            ];
            for &(rva, orig, patch, label) in plan {
                let addr = p.module_base + rva;
                let mut cur = vec![0u8; orig.len()];
                p.read_bytes(addr, &mut cur)?;
                if cur.as_slice() != orig && cur.as_slice() != patch {
                    bail!("随时续约补丁点「{label}」({addr:#X}) 字节不匹配: {cur:02X?}");
                }
            }
            let mut applied: Vec<(usize, Vec<u8>)> = Vec::with_capacity(plan.len());
            for &(rva, orig, patch, _) in plan {
                let addr = p.module_base + rva;
                if let Err(e) = p.patch_code(addr, patch) {
                    for (ra, ro) in applied.into_iter().rev() {
                        let _ = p.patch_code(ra, &ro);
                    }
                    return Err(e);
                }
                applied.push((addr, orig.to_vec()));
            }
            self.contract_renewal_state = Some(TransferUnlockState {
                cave_addr: 0,
                patches: applied,
            });
        }
        self.unlock_contract_renewal_enabled = true;
        Ok("📝 随时续约合同已开启！已解除「无意进行合同谈判」、180 天续约冷却与离队申请拦截，切一下球员界面即可随时与任意本队球员谈判续约".into())
    }

    // ============================================================
    // 16g3. 生涯模式全队比赛状态永远火热（永久 Tier 5 / +2 总评，彻底防止坐板凳/赛后掉到 -2 总评）
    //       - PFM::ComputeFormScore (0x7EA0C78): 直接返回 100
    //       - PFM::ScoreToTier      (0x7EA3638): 直接返回 5 (最高档火热，+2 总评)
    //       开启时立即将当前全队实时状态拉满并刷新 DynamicOverallManager，关闭 100% 还原原版结算
    // ============================================================
    pub fn set_lock_form_hot(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            if let Some(st) = self.form_hot_state.take() {
                for (addr, orig) in st.patches.into_iter().rev() {
                    let _ = p.patch_code(addr, &orig);
                }
            }
            self.lock_form_hot_enabled = false;
            return Ok("已关闭「全队状态永远火热」，恢复原版赛后状态结算".into());
        }

        if self.form_hot_state.is_none() {
            let plan: &[(usize, &[u8], &[u8], &str)] = &[
                (PFM_COMPUTE_SCORE_RVA, &PFM_COMPUTE_SCORE_ORIG, &PFM_COMPUTE_SCORE_PATCH, "PFM::ComputeFormScore"),
                (PFM_SCORE_TO_TIER_RVA, &PFM_SCORE_TO_TIER_ORIG, &PFM_SCORE_TO_TIER_PATCH, "PFM::ScoreToTier"),
            ];
            for &(rva, orig, patch, label) in plan {
                let addr = p.module_base + rva;
                let mut cur = vec![0u8; orig.len()];
                p.read_bytes(addr, &mut cur)?;
                if cur.as_slice() != orig && cur.as_slice() != patch {
                    bail!("状态火热锁定点「{label}」({addr:#X}) 字节不匹配: {cur:02X?}");
                }
            }
            let mut applied: Vec<(usize, Vec<u8>)> = Vec::with_capacity(plan.len());
            for &(rva, orig, patch, _) in plan {
                let addr = p.module_base + rva;
                if let Err(e) = p.patch_code(addr, patch) {
                    for (ra, ro) in applied.into_iter().rev() {
                        let _ = p.patch_code(ra, &ro);
                    }
                    return Err(e);
                }
                applied.push((addr, orig.to_vec()));
            }
            self.form_hot_state = Some(TransferUnlockState {
                cave_addr: 0,
                patches: applied,
            });
        }
        self.lock_form_hot_enabled = true;

        let note = match set_live_squad_form_max(&p) {
            Ok(n) if n > 0 => format!("已立即将当前全队 {n} 人的比赛状态拉满至火热 (+2 总评) 并刷新动态总评"),
            _ => "已预开启，载入生涯存档后全队比赛状态将永远保持火热 (+2 总评)".into(),
        };
        Ok(format!("🔥 全队状态永远火热已开启！{note}（坐再久板凳、踢再多局都不会再掉到 -2 总评）"))
    }

    // ============================================================
    // 16h. 生涯模式 7 项独立士气读写与锁定 & 球队角色(出场时间定位)修改
    //      7 项均可独立开关锁定、独立单次修改任意值、并实时读取全队与单人当前数值：
    //        0. 球队表现 (0x7DF86EC -> 92)
    //        1. 个人表现 (0x7DF75B0 -> 92)
    //        2. 合同薪资 (0x7DF8824 -> 92)
    //        3. 合同年限 (0x7DF5E48 -> 92)
    //        4. 球队角色 (0x7DF8220 -> 92.0f)
    //        5. 出场时间 (0x7DF6D80 -> 92.0f)
    //        6. 综合士气 (0x7DF6430 -> 92)
    // ============================================================
    pub fn any_morale_locked(&self) -> bool {
        self.morale_locks.iter().any(|&b| b)
    }

    pub fn all_morale_locked(&self) -> bool {
        self.morale_locks.iter().all(|&b| b)
    }

    pub fn set_morale_pillar_lock(&mut self, pillar: MoralePillar, on: bool) -> Result<String> {
        let p = self.proc()?;
        let idx = pillar.index();
        let label = pillar.label();
        let (rva, orig, patch) = pmm_pillar_spec(pillar);
        let addr = p.module_base + rva;

        if !on {
            if let Some((saved_addr, saved_orig)) = self.morale_lock_states[idx].take() {
                let _ = p.patch_code(saved_addr, &saved_orig);
            } else {
                let mut cur = vec![0u8; orig.len()];
                if p.read_bytes(addr, &mut cur).is_ok() && cur.as_slice() == patch {
                    let _ = p.patch_code(addr, orig);
                }
            }
            self.morale_locks[idx] = false;
            return Ok(format!("🔓 已解除「{label}」士气锁定，恢复游戏原版结算"));
        }

        if self.morale_lock_states[idx].is_none() {
            let mut cur = vec![0u8; orig.len()];
            p.read_bytes(addr, &mut cur)?;
            if cur.as_slice() != orig && cur.as_slice() != patch {
                bail!("士气锁定点「{label}」({addr:#X}) 字节不匹配: {cur:02X?}");
            }
            if cur.as_slice() != patch {
                p.patch_code(addr, patch)?;
            }
            self.morale_lock_states[idx] = Some((addr, orig.to_vec()));
        }
        self.morale_locks[idx] = true;

        let note = match set_live_morale_pillar(&p, None, Some(pillar), 92) {
            Ok(n) if n > 0 => format!("已同步将当前全队 {n} 人的「{label}」拉满至 92"),
            _ => format!("已预开启，载入生涯存档后「{label}」将永久锁满 92"),
        };
        Ok(format!("🔒 「{label}」永久锁满已开启！{note}"))
    }

    pub fn set_all_morale_locks(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            for pillar in ALL_MORALE_PILLARS {
                let idx = pillar.index();
                if let Some((addr, orig)) = self.morale_lock_states[idx].take() {
                    let _ = p.patch_code(addr, &orig);
                }
                self.morale_locks[idx] = false;
            }
            return Ok("🔓 已解除全部 7 项士气锁定，恢复游戏原版结算".into());
        }

        // 先整体校验再写入，确保原子回滚
        for pillar in ALL_MORALE_PILLARS {
            let (rva, orig, patch) = pmm_pillar_spec(pillar);
            let addr = p.module_base + rva;
            let mut cur = vec![0u8; orig.len()];
            p.read_bytes(addr, &mut cur)?;
            if cur.as_slice() != orig && cur.as_slice() != patch {
                bail!("士气锁定点「{}」({addr:#X}) 字节不匹配: {cur:02X?}", pillar.label());
            }
        }
        let mut newly_applied: Vec<MoralePillar> = Vec::new();
        for pillar in ALL_MORALE_PILLARS {
            let idx = pillar.index();
            if self.morale_lock_states[idx].is_some() {
                self.morale_locks[idx] = true;
                continue;
            }
            let (rva, orig, patch) = pmm_pillar_spec(pillar);
            let addr = p.module_base + rva;
            if let Err(e) = p.patch_code(addr, patch) {
                for rp in newly_applied.into_iter().rev() {
                    let ri = rp.index();
                    if let Some((ra, ro)) = self.morale_lock_states[ri].take() {
                        let _ = p.patch_code(ra, &ro);
                    }
                    self.morale_locks[ri] = false;
                }
                return Err(e);
            }
            self.morale_lock_states[idx] = Some((addr, orig.to_vec()));
            self.morale_locks[idx] = true;
            newly_applied.push(pillar);
        }

        let note = match set_live_morale_pillar(&p, None, None, 92) {
            Ok(n) if n > 0 => format!("已立即将当前全队 {n} 人的全部 7 项士气拉满至 92"),
            _ => "已预开启，载入生涯存档后全部 7 项士气将永久锁满".into(),
        };
        Ok(format!("🔒 全部 7 项士气永久锁满已开启！{note}"))
    }

    pub fn write_live_morale_pillar(
        &self,
        target_pid: Option<u32>,
        pillar: Option<MoralePillar>,
        value: i32,
    ) -> Result<String> {
        let p = self.proc()?;
        let val = value.clamp(0, 100);
        let cnt = set_live_morale_pillar(&p, target_pid, pillar, val)?;
        let what = pillar.map(|x| x.label()).unwrap_or("全部 7 项士气");
        match target_pid {
            Some(pid) => {
                if cnt == 0 {
                    bail!("未在当前生涯执教球队中找到球员 ID={pid}");
                }
                Ok(format!("✨ 已将球员 ID {pid} 的「{what}」写入为 {val}"))
            }
            None => Ok(format!("✨ 已将当前全队 {cnt} 名球员的「{what}」写入为 {val}")),
        }
    }

    pub fn read_live_squad_morale(&self) -> Option<SquadMoraleSummary> {
        let p = self.proc.as_ref()?;
        read_live_squad_morale(p)
    }

    pub fn read_live_player_morale(&self, player_id: u32) -> Option<PlayerMoraleSnapshot> {
        let p = self.proc.as_ref()?;
        read_live_player_morale(p, player_id)
    }

    pub fn read_live_squad_role(&self, player_id: u32) -> Option<u8> {
        let p = self.proc.as_ref()?;
        read_live_squad_role(p, player_id)
    }

    pub fn set_live_squad_role(&self, target_pid: Option<u32>, role_1_to_5: u8) -> Result<String> {
        let p = self.proc()?;
        let (r_cnt, m_cnt) = set_live_squad_role_and_playtime(&p, target_pid, Some(role_1_to_5), true)?;
        let rname = squad_role_name(role_1_to_5);
        match target_pid {
            Some(pid) => {
                if r_cnt == 0 && m_cnt == 0 {
                    bail!("未在当前生涯执教球队中找到球员 ID={pid}（仅支持修改我方当前生涯阵容中的球员）");
                }
                Ok(format!(
                    "⏰ 已将球员 ID {pid} 的出场时间定位修改为「{rname}」，并同步拉满出场时间满意度（切换阵容中心即可看到刷新，保存存档永久生效）"
                ))
            }
            None => {
                if r_cnt == 0 && m_cnt == 0 {
                    bail!("当前生涯阵容列表为空，请先载入生涯模式存档");
                }
                Ok(format!(
                    "⏰ 全队出场时间定位修改成功！已将 {r_cnt} 名球员统一改为「{rname}」，并同步拉满 {m_cnt} 人的出场时间满意度（保存存档永久生效）"
                ))
            }
        }
    }

    pub fn set_disabled_goals(&mut self, home: bool, away: bool) -> Result<String> {
        const DISABLE_ALL_GOALS_MASK: u64 = 0x0F; // 4 bits -> popcnt == 4
        let p = self.proc()?;
        if home || away {
            let rules = get_match_rules(&p, self.gameplay_ptr_addr)?;
            self.install_goal_hook(&p)?;
            p.write::<u64>(rules + 0x17E0, if home { DISABLE_ALL_GOALS_MASK } else { 0 })?;
            p.write::<u64>(rules + 0x17E8, if away { DISABLE_ALL_GOALS_MASK } else { 0 })?;
        } else {
            if let Ok(rules) = get_match_rules(&p, self.gameplay_ptr_addr) {
                let _ = p.write::<u64>(rules + 0x17E0, 0);
                let _ = p.write::<u64>(rules + 0x17E8, 0);
            }
            self.remove_goal_hook(&p);
        }
        self.disable_home_goal = home;
        self.disable_away_goal = away;
        Ok(format!(
            "禁止进球已更新 (全模式直拦): 禁主队进球(封客门)={} / 禁客队进球(封主门)={}（球进网直接判无效并改判门球/角球，不计分）",
            if home { "开" } else { "关" },
            if away { "开" } else { "关" }
        ))
    }

    /// 同步 MatchRules 中的进球封锁 / 金球 / 进球倍数状态到 UI
    pub fn sync_match_rules(&mut self) {
        let Some(p) = self.proc.as_ref() else { return };
        let Ok(rules) = get_match_rules(p, self.gameplay_ptr_addr) else { return };
        if let Ok(m0) = p.read::<u64>(rules + 0x17E0) {
            self.disable_home_goal = m0 != 0;
        }
        if let Ok(m1) = p.read::<u64>(rules + 0x17E8) {
            self.disable_away_goal = m1 != 0;
        }
        if let Ok(g0) = p.read::<u8>(rules + 0x16C8) {
            self.golden_home = g0 != 0;
        }
        if let Ok(g1) = p.read::<u8>(rules + 0x16C9) {
            self.golden_away = g1 != 0;
        }
        if let Ok(v0) = p.read::<i32>(rules + 0x16DC) {
            if (1..=99).contains(&v0) {
                self.home_goal_val = v0;
            }
        }
        if let Ok(v1) = p.read::<i32>(rules + 0x16E0) {
            if (1..=99).contains(&v1) {
                self.away_goal_val = v1;
            }
        }
    }

    // ============================================================
    // 17. Cat 1: 下一球金球制胜 (lxSetNextGoalGoldenGoal @ 0x6DB0E20)
    //     MatchRules + 0x16C8 + team (u8)
    // ============================================================
    pub fn set_golden_goal(&mut self, home: bool, away: bool) -> Result<String> {
        let p = self.proc()?;
        let rules = get_match_rules(&p, self.gameplay_ptr_addr)?;
        p.write::<u8>(rules + 0x16C8, u8::from(home))?;
        p.write::<u8>(rules + 0x16C9, u8::from(away))?;
        self.golden_home = home;
        self.golden_away = away;
        Ok(format!(
            "金球制胜: 主队={} / 客队={}",
            if home { "下一球直接获胜" } else { "关闭" },
            if away { "下一球直接获胜" } else { "关闭" }
        ))
    }

    // ============================================================
    // 18. Cat 1: 进球倍数 / 一球顶 N 球 (lxSetMoneyBallGoalValue @ 0x6DB0DB0)
    //     MatchRules + 0x16DC (主队 i32), +0x16E0 (客队 i32)
    // ============================================================
    pub fn set_goal_value(&mut self, home_val: i32, away_val: i32) -> Result<String> {
        let p = self.proc()?;
        let rules = get_match_rules(&p, self.gameplay_ptr_addr)?;
        let hv = home_val.clamp(1, 99);
        let av = away_val.clamp(1, 99);
        p.write::<i32>(rules + 0x16DC, hv)?;
        p.write::<i32>(rules + 0x16E0, av)?;
        self.home_goal_val = hv;
        self.away_goal_val = av;
        Ok(format!("进球分值已设: 主队 1球={hv}分 / 客队 1球={av}分"))
    }

    // ============================================================
    // 19. Cat 1: 局内实时修改 CPU 难度 (lxSetCPUDifficulty @ 0x6D9A994)
    //     MatchData + 0xFF2C + team*0x10: { f32 atk_s, f32 def_s, i32 atk_lvl, i32 def_lvl }
    // ============================================================
    pub fn set_cpu_difficulty(&self, level: i32) -> Result<String> {
        let &(lvl, name, scalar) = DIFFICULTY_LEVELS
            .iter()
            .find(|&&(id, _, _)| id == level)
            .ok_or_else(|| anyhow!("无效的难度等级: {level}"))?;
        let p = self.proc()?;
        let mdata = get_match_data(&p, self.gameplay_ptr_addr)?;
        for team in 0..2usize {
            let base = mdata + 0xFF2C + team * 0x10;
            p.write::<f32>(base, scalar)?;
            p.write::<f32>(base + 4, scalar)?;
            p.write::<i32>(base + 8, lvl)?;
            p.write::<i32>(base + 12, lvl)?;
            // +0x11290 + team*0x20 bit 0 = 传奇/竞争者标记 (level >= 5)
            let flag_addr = mdata + 0x11290 + team * 0x20;
            if let Ok(mut flags) = p.read::<u64>(flag_addr) {
                if lvl >= 5 {
                    flags |= 1;
                } else {
                    flags &= !1;
                }
                let _ = p.write::<u64>(flag_addr, flags);
            }
        }
        Ok(format!("局内 CPU 难度已切换为: {name} (Lv.{lvl})"))
    }

    /// 读取当前局内 CPU 难度等级 (MatchData + 0xFF34)
    pub fn read_cpu_difficulty(&self) -> Option<i32> {
        let p = self.proc.as_ref()?;
        let md = get_match_data(p, self.gameplay_ptr_addr).ok()?;
        p.read::<i32>(md + 0xFF34).ok()
    }

    // ============================================================
    // 20. 疯狗逼抢模式 (AttribDBRuntime_gameplayattribdb + DebugFlags+0xE80)
    //     - 全队逼抢 TeamPress: 持续 9999s 永不耗尽、0.01s 瞬满冷却、0s 延迟、丢球第0秒拉满紧逼、
    //       抢断后再丢球不自动关闭、开启半场双人死盯包夹、零距离贴身、双人冲刺速度 1.0x
    //     - 协防 Contain (RB/R1) & 双人局部围抢 PartialTeamPress (双击 RB/R1):
    //       持续 999s 永不脱力、0s 冷却惩罚、全速追击 (1.0x)、零距离贴脸死缠
    //     - AI 自动主动上抢 (AutoTackle):
    //       DebugFlags+0xE80 = 1 (lxSetAiAllowAutoTackleOverride) +
    //       Tackle_AutoTackle_RestrictedToUser = 0 + 丢球瞬间0延迟反抢
    //     - 全部写入前精确备份原字节，关闭/重置/断开时 100% 原样恢复
    // ============================================================
    pub fn set_mad_dog_press(&mut self, on: bool) -> Result<String> {
        let p = self.proc()?;
        if !on {
            self.mad_dog_flag.store(false, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(20));
            let n = self.mad_dog_backup.len();
            for (addr, orig) in self.mad_dog_backup.drain(..).rev() {
                let _ = p.write_bytes(addr, &orig);
            }
            if let Ok(dbg) = get_debug_flags(&p, self.gameplay_ptr_addr) {
                let _ = p.write::<u8>(dbg + 0xE80, 0);
            }
            let mode = self.team_mode.lock().clone();
            let _ = clear_mad_dog_team_press(&p, self.gameplay_ptr_addr, &self.cfg.stamina, &mode);
            self.mad_dog_press_enabled = false;
            return Ok(if n > 0 {
                format!("已关闭疯狗逼抢模式，已还原全部 {n} 项原始逼抢/协防/抢断参数并关闭常驻全队逼抢")
            } else {
                "疯狗逼抢模式已关闭".into()
            });
        }
        if self.mad_dog_press_enabled {
            self.mad_dog_flag.store(true, Ordering::Relaxed);
            let _ = self.ensure_worker();
            return Ok("疯狗逼抢模式已处于开启状态".into());
        }

        // 解析 Frostbite 全局 Gameplay Tuning 根节点: *(*0xC377010 + 0x08) = AttribDBRuntime_gameplayattribdb
        let g = p
            .read::<u64>(p.module_base + 0xC377010)
            .ok()
            .filter(|&v| is_valid_ptr(v))
            .ok_or_else(|| anyhow!("未定位到 Gameplay Tuning 根节点 (请等待游戏加载完成)"))?;
        let p1 = p
            .read::<u64>(g as usize)
            .ok()
            .filter(|&v| is_valid_ptr(v))
            .ok_or_else(|| anyhow!("Gameplay Tuning p1 为空"))?;
        let p2 = p
            .read::<u64>(p1 as usize + 0x08)
            .ok()
            .filter(|&v| is_valid_ptr(v))
            .ok_or_else(|| anyhow!("AttribDBRuntime_gameplayattribdb 为空"))? as usize;

        struct Patcher<'a> {
            p: &'a GameProcess,
            backup: Vec<(usize, Vec<u8>)>,
        }
        impl<'a> Patcher<'a> {
            fn deref_tagged(&self, base_addr: usize, off: usize) -> Option<usize> {
                let v = self.p.read::<u64>(base_addr + off).ok()? & !7;
                is_valid_ptr(v).then_some(v as usize)
            }
            fn bytes(&mut self, addr: usize, data: &[u8]) {
                let mut orig = vec![0u8; data.len()];
                if self.p.read_bytes(addr, &mut orig).is_ok() && self.p.write_bytes(addr, data).is_ok() {
                    self.backup.push((addr, orig));
                }
            }
            fn f32(&mut self, addr: usize, val: f32) {
                self.bytes(addr, &val.to_le_bytes());
            }
            fn i32(&mut self, addr: usize, val: i32) {
                self.bytes(addr, &val.to_le_bytes());
            }
            fn u8(&mut self, addr: usize, val: u8) {
                self.bytes(addr, &[val]);
            }
            fn curve_y(&mut self, schema: usize, field_off: usize, mut map_y: impl FnMut(f32) -> f32) {
                let Some(cptr) = self.deref_tagged(schema, field_off) else { return };
                let Ok(arr) = self.p.read::<u64>(cptr + 0x18) else { return };
                if !is_valid_ptr4(arr) {
                    return;
                }
                let cnt = self.p.read::<u32>(arr as usize - 4).unwrap_or(0) as usize;
                if cnt == 0 || cnt > 32 {
                    return;
                }
                for i in 0..cnt {
                    let y_addr = arr as usize + i * 28 + 16;
                    if let Ok(cur_y) = self.p.read::<f32>(y_addr) {
                        let ny = map_y(cur_y);
                        if (ny - cur_y).abs() > 1e-5 {
                            self.f32(y_addr, ny);
                        }
                    }
                }
            }
        }

        let mut pt = Patcher { p: &p, backup: Vec::with_capacity(64) };

        // 1. gp_positioning (p2 + 0x038)
        if let Some(pos_grp) = pt.deref_tagged(p2, 0x038) {
            // 1a-0. gp_positioning_defending_attributes (+0x0A0): TeamPressTightnessMapping (+0x170) 全距拉满 1.0
            if let Some(def_attr) = pt.deref_tagged(pos_grp, 0x0A0) {
                pt.curve_y(def_attr, 0x170, |_| 1.0);
            }

            // 1a. gp_positioning_defense_general (+0x0A8): TeamPress 全队逼抢无冷却 + 永不耗尽 + 零延迟 + 双人包夹
            if let Some(def_gen) = pt.deref_tagged(pos_grp, 0x0A8) {
                pt.u8(def_gen + 0x0BD, 0); // teamPressDisactivateAfterPossessionGain = false
                pt.u8(def_gen + 0x0BC, 0); // teamPressDisableDoubleManMarkingInDefenderHalf = false
                pt.f32(def_gen + 0x0A4, 0.10); // DfMarkingDistWhenTeamPress (1.0 -> 0.10)
                pt.f32(def_gen + 0x0A8, 0.0); // depthThresholdForAggressiveInterception (0.3 -> 0.0)
                pt.f32(def_gen + 0x0B0, 1.0); // teamPressDefensiveTightnessReductionFactor (0.9 -> 1.0)
                pt.curve_y(def_gen, 0x38, |y| if y > 1.0 { 9999.0 } else { y }); // Discharging 45s -> 9999s
                pt.curve_y(def_gen, 0x68, |y| if y > 0.1 { 0.01 } else { y }); // Charging 100s..70s -> 0.01s
                pt.curve_y(def_gen, 0x58, |_| 0.0); // DelaySinceDefending 2.0s -> 0.0s
                pt.curve_y(def_gen, 0x80, |_| 1.0); // TightnessSinceDefending 第0秒即 1.0
                pt.curve_y(def_gen, 0x88, |_| 1.0); // possessorDoubleTeamSpeedModifier 0.3x -> 1.0x
            }

            // 1b. gp_positioning_contain (+0x0C0): RB/R1 协防逼抢无限时长 + 零冷却 + 贴身
            if let Some(contain) = pt.deref_tagged(pos_grp, 0x0C0) {
                for off in [0x038, 0x040, 0x074, 0x078, 0x080, 0x084] {
                    pt.f32(contain + off, 999.0);
                }
                for off in [0x058, 0x070] {
                    pt.f32(contain + off, 0.0);
                }
                pt.f32(contain + 0x048, 0.5); // containMarkingTopRated (6.5 -> 0.5)
                pt.f32(contain + 0x050, 0.8); // containMarkingLowRated (9.0 -> 0.8)
            }

            // 1c. gp_positioning_partialteampress (+0x128): 双击 RB/R1 双人围抢无限时长 + 零冷却 + 全速贴身
            if let Some(ptp) = pt.deref_tagged(pos_grp, 0x128) {
                pt.f32(ptp + 0x074, 0.0); // partialTeamPressCooldownMultiplier (1.0 -> 0.0)
                for off in [0x058, 0x06C, 0x070, 0x084, 0x08C, 0x09C] {
                    pt.f32(ptp + off, 999.0);
                }
                for off in [0x05C, 0x060, 0x064, 0x068, 0x088, 0x0A0] {
                    pt.f32(ptp + off, 0.0);
                }
                pt.curve_y(ptp, 0x40, |_| 0.1); // DistCloseToGoal
                pt.curve_y(ptp, 0x30, |_| 0.2); // DistFarFromGoal
                pt.curve_y(ptp, 0x28, |_| 1.0); // MaxSpeedChasing (0.42 -> 1.0)
                pt.curve_y(ptp, 0x38, |_| 1.0); // MaxSpeedGoalSide (0.40 -> 1.0)
            }
        }

        // 2. gp_defense -> tackling (p2 + 0x138 -> +0x050): AI 队友自动主动上抢 + 零延迟反抢
        if let Some(def_grp) = pt.deref_tagged(p2, 0x138) {
            if let Some(tackle) = pt.deref_tagged(def_grp, 0x050) {
                pt.u8(tackle + 0x1D8, 0); // Tackle_AutoTackle_RestrictedToUser = false
                pt.f32(tackle + 0x130, 0.0); // Tackle_AutoTackle_PossessionDisabledTicks (30 -> 0)
                pt.i32(tackle + 0x124, 0); // Tackle_EffortToAutoDelay (6 -> 0)
            }
        }

        if pt.backup.is_empty() {
            bail!("未能定位到逼抢调优参数内存块");
        }
        let n = pt.backup.len();
        self.mad_dog_backup = pt.backup;
        self.mad_dog_press_enabled = true;
        self.mad_dog_flag.store(true, Ordering::Relaxed);
        let _ = self.ensure_worker();
        let mode = self.team_mode.lock().clone();
        let live_now = apply_mad_dog_press_tick(&p, self.gameplay_ptr_addr, &self.cfg.stamina, &mode).is_ok();
        let live_note = if live_now {
            "当前比赛已立刻强制锁定我方全队逼抢激活 + AI 自动上抢！"
        } else {
            "进比赛后将自动锁定我方全队逼抢激活 + AI 自动上抢！"
        };
        Ok(format!(
            "🐕 疯狗逼抢模式已开启（{n} 项底层参数已注入，{live_note}免按十字键，仅强化我方全队逼抢/RB协防全速贴身，建议配合「我方无限体力[F2]」）"
        ))
    }

    // ============================================================
    // 20b. 单边黑哨引擎 (CheckerFoul + FoulJudge + FoulFinalize + FoulEval)
    //      1) 我方犯规不吃牌 (零黄牌/零两黄/零直红，对手照常吃牌)
    //      2) 我方犯规彻底不吹哨 (单边免吹，不给任意球/点球/牌，对手照常吹)
    //      3) 对面禁区内一碰就点球 (仅对手在对方禁区发生身体接触时强制过判罚阈值)
    // ============================================================
    fn ensure_black_whistle_hooks(&mut self) -> Result<usize> {
        let p = self.proc()?;
        let base = p.module_base;
        let cave = base + BLACK_WHISTLE_CAVE_RVA;
        if self.black_whistle_state.is_some() {
            return Ok(cave);
        }

        let eval_addr = base + BW_EVAL_RVA;
        let card_addr = base + BW_CARD_RVA;
        let fin_addr = base + BW_FIN_RVA;
        let foul_addr = base + BW_FOUL_RVA;
        let pre_addr = base + BW_PRE_RVA;

        // 校验目标字节防止版本错位
        let mut chk = [0u8; 11];
        p.read_bytes(eval_addr, &mut chk[..8])?;
        if chk[..8] != BW_EVAL_ORIG && chk[0] != 0xE9 {
            bail!("CheckerFoul::Eval 特征字节不匹配，已安全取消安装黑哨 Hook");
        }
        p.read_bytes(card_addr, &mut chk[..7])?;
        if chk[..7] != BW_CARD_ORIG && chk[0] != 0xE9 {
            bail!("FoulJudge 发牌判定特征字节不匹配，已安全取消");
        }
        p.read_bytes(fin_addr, &mut chk[..5])?;
        if chk[..5] != BW_FIN_ORIG && chk[0] != 0xE8 {
            bail!("FoulFinalize 调用点特征字节不匹配，已安全取消");
        }
        p.read_bytes(foul_addr, &mut chk[..11])?;
        if chk[..11] != BW_FOUL_ORIG && chk[0] != 0xE9 {
            bail!("FoulEval 判罚阈值特征字节不匹配，已安全取消");
        }
        p.read_bytes(pre_addr, &mut chk[..10])?;
        if chk[..10] != BW_PRE_ORIG && chk[0] != 0xE9 {
            bail!("FoulDetector 接触预判特征字节不匹配，已安全取消");
        }

        // 构造共享控制块 (+0x00 our_side, +0x04 no_cards, +0x08 no_fouls, +0x0C opp_box_pk, +0x10 0.5f)
        // 与 5 个精准无栈漂移 x64 跳板
        let our_side_addr = cave;
        let no_cards_addr = cave + 0x04;
        let no_fouls_addr = cave + 0x08;
        let opp_pk_addr = cave + 0x0C;
        let boost_addr = cave + 0x10;

        struct BwAsm {
            base: usize,
            buf: Vec<u8>,
            labels: HashMap<&'static str, usize>,
            fixups: Vec<(usize, Result<usize, &'static str>, usize)>,
        }
        impl BwAsm {
            fn new(base: usize) -> Self {
                let mut buf = vec![0u8; 0x20];
                buf[0x10..0x14].copy_from_slice(&0.5f32.to_le_bytes());
                Self { base, buf, labels: HashMap::new(), fixups: Vec::new() }
            }
            fn label(&mut self, name: &'static str) -> usize {
                let a = self.base + self.buf.len();
                self.labels.insert(name, a);
                a
            }
            fn emit(&mut self, bytes: &[u8]) {
                self.buf.extend_from_slice(bytes);
            }
            fn rel_abs(&mut self, target: usize, trail: usize) {
                let pos = self.buf.len();
                self.buf.extend_from_slice(&[0; 4]);
                self.fixups.push((pos, Ok(target), trail));
            }
            fn rel_lbl(&mut self, name: &'static str) {
                let pos = self.buf.len();
                self.buf.extend_from_slice(&[0; 4]);
                self.fixups.push((pos, Err(name), 0));
            }
            fn finish(mut self) -> Result<Vec<u8>> {
                for (pos, tgt, trail) in self.fixups {
                    let dst = match tgt {
                        Ok(a) => a,
                        Err(name) => *self.labels.get(name).ok_or_else(|| anyhow!("missing label {name}"))?,
                    };
                    let next_ip = self.base + pos + 4 + trail;
                    let disp = i32::try_from(dst as i64 - next_ip as i64)
                        .map_err(|_| anyhow!("黑哨跳板相对偏移越界"))?;
                    self.buf[pos..pos + 4].copy_from_slice(&disp.to_le_bytes());
                }
                Ok(self.buf)
            }
        }

        let mut a = BwAsm::new(cave);

        // --- HOOK A (patches 0x1AB2E82: test al, al; je 0x1AB2FC1) ---
        // 仅在开启「我方犯规彻底不吹哨」时拦截我方犯规；绝不在 FoulFinalize 之后篡改 BookingType，避免破坏点球过场状态机
        let hook_a = a.label("HOOK_A");
        a.emit(&[0x84, 0xC0]); // test al, al
        a.emit(&[0x0F, 0x84]);
        a.rel_abs(base + 0x1AB_2FC1, 0);
        a.emit(&[0x83, 0x3D]);
        a.rel_abs(no_fouls_addr, 1);
        a.emit(&[0x00]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("A_PASS");
        a.emit(&[0x8B, 0x83, 0x58, 0x02, 0x00, 0x00]); // mov eax, [rbx+0x258] (fouler_team_side)
        a.emit(&[0x3B, 0x05]);
        a.rel_abs(our_side_addr, 0);
        a.emit(&[0x0F, 0x84]);
        a.rel_abs(base + 0x1AB_2FC1, 0); // OUR foul -> suppress completely!
        a.label("A_PASS");
        a.emit(&[0xE9]);
        a.rel_abs(base + 0x1AB_2E8A, 0);

        // --- HOOK B (patches 0x6A309B4: cmp byte [rsi+0x18A], 0) ---
        // BookingType 枚举：1=NoBooking, 2=Warning(口头警告/判点球指向点球点，无牌), 3=黄牌, 4/5=蓝牌, 6=两黄, 7=直红
        // 与 EA 原生 NoBookings (0x6A309BD) 保持一致：仅把 >=3 (真正出牌) 降为 1，保留 2 (WarningPK) 让点球过场顺畅进行
        let hook_b = a.label("HOOK_B");
        a.emit(&[0x83, 0x3D]);
        a.rel_abs(no_cards_addr, 1);
        a.emit(&[0x00]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("B_ORIG");
        a.emit(&[0x3B, 0x1D]); // cmp ebx, [OUR_SIDE]
        a.rel_abs(our_side_addr, 0);
        a.emit(&[0x0F, 0x85]);
        a.rel_lbl("B_ORIG");
        a.emit(&[0x83, 0xF8, 0x03]); // cmp eax, 3 (3=Yellow, 4/5=Blue, 6=2ndYellow, 7=Red)
        a.emit(&[0x0F, 0x8C]); // jl B_ORIG (保留 1=NoBooking 与 2=Warning)
        a.rel_lbl("B_ORIG");
        a.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (NoBooking)
        a.emit(&[0xE9]);
        a.rel_abs(base + 0x6A3_09DA, 0);
        a.label("B_ORIG");
        a.emit(&BW_CARD_ORIG);
        a.emit(&[0xE9]);
        a.rel_abs(base + 0x6A3_09BB, 0);

        // --- HOOK C (patches 0x1AB3428: call 0x6C37C34 -> call HOOK_C) ---
        // 在 FoulFinalize 之前兜底把所有 >=3 的延迟/追加出牌降为 1，不篡改 rdx，让 FoulFinalize 原样初始化点球过场(WarningPK=2, choreo=0x2E)
        let hook_c = a.label("HOOK_C");
        a.emit(&[0x83, 0x3D]);
        a.rel_abs(no_cards_addr, 1);
        a.emit(&[0x00]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("C_TAIL");
        a.emit(&[0x8B, 0x41, 0x18]); // mov eax, [rcx+0x18] (fouler_team_side)
        a.emit(&[0x3B, 0x05]);
        a.rel_abs(our_side_addr, 0);
        a.emit(&[0x0F, 0x85]);
        a.rel_lbl("C_TAIL");
        a.emit(&[0x83, 0x79, 0x64, 0x03]); // cmp dword [rcx+0x64], 3 (仅拦截真正出牌 >=3)
        a.emit(&[0x7C, 0x07]); // jl +7
        a.emit(&[0xC7, 0x41, 0x64, 0x01, 0x00, 0x00, 0x00]); // BookingType = 1 (FoulFinalize 会为点球自动配好 WarningPK=2 无牌过场)
        a.label("C_TAIL");
        a.emit(&[0xE9]);
        a.rel_abs(base + 0x6C3_7C34, 0);

        // --- HOOK D (patches 0x6A2E25D: 11 bytes before vcomiss xmm0, [r13]) ---
        // 使用 [rdi+0x342B0] 作为主客队阵营 (0=主, 1=客, 半场不翻转) 对比 our_side，
        // 仅在调用 IsPosInDefendingPenaltyBox 时通过 Team[side] 读取会随半场翻转的防守球门方向 ([+0x488])
        let hook_d = a.label("HOOK_D");
        a.emit(&[0x8B, 0x05]);
        a.rel_abs(no_fouls_addr, 0);
        a.emit(&[0x0B, 0x05]);
        a.rel_abs(opp_pk_addr, 0);
        a.emit(&[0x85, 0xC0]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_ORIG");
        a.emit(&[0x8B, 0x8F, 0xB0, 0x42, 0x03, 0x00]); // mov ecx, [rdi+0x342B0] (fouler_team_side: 0=Home, 1=Away)
        a.emit(&[0x83, 0xF9, 0x01]);
        a.emit(&[0x0F, 0x87]);
        a.rel_lbl("D_ORIG");
        // Check 1: our_no_fouls -> OUR foul immediately returns 0 (NoFoul)
        a.emit(&[0x83, 0x3D]);
        a.rel_abs(no_fouls_addr, 1);
        a.emit(&[0x00]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_CHK_PK");
        a.emit(&[0x3B, 0x0D]); // cmp ecx, [OUR_SIDE]
        a.rel_abs(our_side_addr, 0);
        a.emit(&[0x0F, 0x84]);
        a.rel_abs(base + 0x6A2_E64F, 0);
        // Check 2: opp_box_penalty -> OPP defender touches our attacker inside OPP penalty box
        a.label("D_CHK_PK");
        a.emit(&[0x83, 0x3D]);
        a.rel_abs(opp_pk_addr, 1);
        a.emit(&[0x00]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_ORIG");
        a.emit(&[0x8B, 0x05]); // mov eax, [OUR_SIDE]
        a.rel_abs(our_side_addr, 0);
        a.emit(&[0x83, 0xF8, 0x01]);
        a.emit(&[0x0F, 0x87]);
        a.rel_lbl("D_ORIG");
        a.emit(&[0x39, 0xC1]); // cmp ecx, eax (fouler_team_side == our_side?)
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_ORIG"); // ignore our own defense!
        // Require raw contact_score ([r14]) > 0.0f so zero-contact dribbling never phantom-whistles
        a.emit(&[0xC4, 0xC1, 0x7A, 0x10, 0x06]); // vmovss xmm0, [r14]
        a.emit(&[0xC5, 0xF0, 0x57, 0xC9]); // vxorps xmm1, xmm1, xmm1
        a.emit(&[0xC5, 0xF8, 0x2E, 0xC1]); // vucomiss xmm0, xmm1
        a.emit(&[0x0F, 0x86]);
        a.rel_lbl("D_ORIG");
        // Resolve opponent's current defending pitch end ([Team[ecx]+0x80]->[0]+0x488)
        a.emit(&[0x48, 0x8B, 0x47, 0x28]); // mov rax, [rdi+0x28]
        a.emit(&[0x48, 0x85, 0xC0]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_ORIG");
        a.emit(&[0x48, 0x8B, 0x40, 0x38]); // mov rax, [rax+0x38]
        a.emit(&[0x48, 0x85, 0xC0]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_ORIG");
        a.emit(&[0x48, 0x8B, 0x04, 0xC8]); // mov rax, [rax+rcx*8]
        a.emit(&[0x48, 0x85, 0xC0]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_ORIG");
        a.emit(&[0x48, 0x8B, 0x80, 0x80, 0x00, 0x00, 0x00]); // mov rax, [rax+0x80]
        a.emit(&[0x48, 0x85, 0xC0]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_ORIG");
        a.emit(&[0x48, 0x8B, 0x00]); // mov rax, [rax]
        a.emit(&[0x48, 0x85, 0xC0]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_ORIG");
        a.emit(&[0x8B, 0x90, 0x88, 0x04, 0x00, 0x00]); // mov edx, [rax+0x488] (opp_defending_end)
        a.emit(&[0x48, 0x8B, 0x4F, 0x40]); // mov rcx, [rdi+0x40] (pitch)
        a.emit(&[0x48, 0x85, 0xC9]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_ORIG");
        a.emit(&[0x4C, 0x8D, 0x87, 0xD0, 0x42, 0x03, 0x00]); // lea r8, [rdi+0x342D0] (contact pos)
        a.emit(&[0x48, 0x83, 0xEC, 0x20]);
        a.emit(&[0xE8]);
        a.rel_abs(base + 0x248_2E88, 0); // IsPosInDefendingPenaltyBox
        a.emit(&[0x48, 0x83, 0xC4, 0x20]);
        a.emit(&[0x84, 0xC0]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("D_ORIG");
        a.emit(&[0xC4, 0xC1, 0x7A, 0x10, 0x45, 0x00]); // vmovss xmm0, [r13+0] (foul threshold)
        a.emit(&[0xC5, 0xFA, 0x58, 0x05]); // vaddss xmm0, xmm0, [BOOST_F32]
        a.rel_abs(boost_addr, 0);
        a.emit(&[0xC4, 0xC1, 0x7A, 0x11, 0x06]); // vmovss [r14], xmm0
        a.emit(&[0xE9]);
        a.rel_abs(base + 0x6A2_E274, 0); // guaranteed foul -> PENALTY KICK!
        a.label("D_ORIG");
        a.emit(&[0x44, 0x38, 0x7D, 0x67]); // cmp byte [rbp+0x67], r15b
        a.emit(&[0x0F, 0x85]);
        a.rel_abs(base + 0x6A2_E274, 0);
        a.emit(&[0xC4, 0xC1, 0x7A, 0x10, 0x06]); // vmovss xmm0, [r14]
        a.emit(&[0xE9]);
        a.rel_abs(base + 0x6A2_E268, 0);

        // --- HOOK E (patches 0x206F2C3: vcomiss xmm9, [rdi]; jbe 0x206F633, 10 bytes) ---
        // FoulDetector::CheckFoul 的前置接触门槛：游戏会在此处把轻度身体接触提前过滤掉，导致根本进不了 FoulEval；
        // 开启「对面禁区内一碰就点球」时，对手在对方禁区内任何 >0 的身体接触直接放行进入犯规/点球流程
        let hook_e = a.label("HOOK_E");
        a.emit(&[0x83, 0x3D]);
        a.rel_abs(opp_pk_addr, 1);
        a.emit(&[0x00]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0x41, 0x8B, 0x86, 0xB0, 0x42, 0x03, 0x00]); // mov eax, [r14+0x342B0] (fouler_team_side)
        a.emit(&[0x83, 0xF8, 0x01]);
        a.emit(&[0x0F, 0x87]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0x8B, 0x0D]); // mov ecx, [OUR_SIDE]
        a.rel_abs(our_side_addr, 0);
        a.emit(&[0x83, 0xF9, 0x01]);
        a.emit(&[0x0F, 0x87]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0x39, 0xC8]); // cmp eax, ecx (fouler_side == our_side?)
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0xC5, 0xF8, 0x57, 0xC0]); // vxorps xmm0, xmm0, xmm0
        a.emit(&[0xC4, 0x61, 0x78, 0x2E, 0xC8]); // vucomiss xmm9, xmm0 (require contact_score > 0.0f)
        a.emit(&[0x0F, 0x86]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0x49, 0x8B, 0x4E, 0x28]); // mov rcx, [r14+0x28]
        a.emit(&[0x48, 0x85, 0xC9]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0x48, 0x8B, 0x49, 0x38]); // mov rcx, [rcx+0x38]
        a.emit(&[0x48, 0x85, 0xC9]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0x48, 0x8B, 0x0C, 0xC1]); // mov rcx, [rcx+rax*8]
        a.emit(&[0x48, 0x85, 0xC9]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0x48, 0x8B, 0x89, 0x80, 0x00, 0x00, 0x00]); // mov rcx, [rcx+0x80]
        a.emit(&[0x48, 0x85, 0xC9]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0x48, 0x8B, 0x09]); // mov rcx, [rcx]
        a.emit(&[0x48, 0x85, 0xC9]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0x8B, 0x91, 0x88, 0x04, 0x00, 0x00]); // mov edx, [rcx+0x488] (opp_defending_end)
        a.emit(&[0x49, 0x8B, 0x4E, 0x40]); // mov rcx, [r14+0x40] (pitch)
        a.emit(&[0x48, 0x85, 0xC9]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0x4D, 0x8D, 0x86, 0xD0, 0x42, 0x03, 0x00]); // lea r8, [r14+0x342D0] (contact pos)
        a.emit(&[0x48, 0x83, 0xEC, 0x20]);
        a.emit(&[0xE8]);
        a.rel_abs(base + 0x248_2E88, 0); // IsPosInDefendingPenaltyBox
        a.emit(&[0x48, 0x83, 0xC4, 0x20]);
        a.emit(&[0x84, 0xC0]);
        a.emit(&[0x0F, 0x84]);
        a.rel_lbl("E_ORIG");
        a.emit(&[0xC5, 0x7A, 0x10, 0x0F]); // vmovss xmm9, [rdi] (threshold)
        a.emit(&[0xC4, 0x61, 0x32, 0x58, 0x0D]); // vaddss xmm9, xmm9, [BOOST_F32]
        a.rel_abs(boost_addr, 0);
        a.emit(&[0xE9]);
        a.rel_abs(base + 0x206_F2CD, 0); // bypass pre-check -> FoulEval -> PENALTY KICK!
        a.label("E_ORIG");
        a.emit(&[0xC5, 0x78, 0x2F, 0x0F]); // vcomiss xmm9, [rdi]
        a.emit(&[0x0F, 0x86]);
        a.rel_abs(base + 0x206_F633, 0);
        a.emit(&[0xE9]);
        a.rel_abs(base + 0x206_F2CD, 0);

        let blob = a.finish()?;
        if blob.len() > 0x480 {
            bail!("黑哨跳板代码超出预留空间 ({} bytes)", blob.len());
        }

        // 先写入 RWX 代码洞并设置初始 our_side，再装 5 个 5-byte 跳转补丁
        p.make_rwx(cave, 0x480)?;
        p.write_bytes(cave, &blob)?;

        let make_jmp = |from: usize, to: usize, total_len: usize| -> Result<Vec<u8>> {
            let rel = i32::try_from(to as i64 - (from as i64 + 5))
                .map_err(|_| anyhow!("跳转偏移越界"))?;
            let mut v = vec![0x90u8; total_len];
            v[0] = 0xE9;
            v[1..5].copy_from_slice(&rel.to_le_bytes());
            Ok(v)
        };
        let make_call = |from: usize, to: usize| -> Result<Vec<u8>> {
            let rel = i32::try_from(to as i64 - (from as i64 + 5))
                .map_err(|_| anyhow!("调用偏移越界"))?;
            let mut v = vec![0xE8u8; 5];
            v[1..5].copy_from_slice(&rel.to_le_bytes());
            Ok(v)
        };

        p.patch_code(eval_addr, &make_jmp(eval_addr, hook_a, 8)?)?;
        p.patch_code(card_addr, &make_jmp(card_addr, hook_b, 7)?)?;
        p.patch_code(fin_addr, &make_call(fin_addr, hook_c)?)?;
        p.patch_code(foul_addr, &make_jmp(foul_addr, hook_d, 11)?)?;
        p.patch_code(pre_addr, &make_jmp(pre_addr, hook_e, 10)?)?;

        self.black_whistle_state = Some(TransferUnlockState {
            cave_addr: cave,
            patches: vec![
                (eval_addr, BW_EVAL_ORIG.to_vec()),
                (card_addr, BW_CARD_ORIG.to_vec()),
                (fin_addr, BW_FIN_ORIG.to_vec()),
                (foul_addr, BW_FOUL_ORIG.to_vec()),
                (pre_addr, BW_PRE_ORIG.to_vec()),
            ],
        });
        Ok(cave)
    }

    fn sync_black_whistle_flags(&mut self) -> Result<()> {
        let any_on = self.bw_no_cards || self.bw_no_fouls || self.bw_opp_box_pk;
        if !any_on {
            self.black_whistle_flag.store(false, Ordering::Relaxed);
            if let Some(st) = self.black_whistle_state.take() {
                if let Some(p) = &self.proc {
                    let _ = p.write::<u32>(st.cave_addr + 0x04, 0);
                    let _ = p.write::<u32>(st.cave_addr + 0x08, 0);
                    let _ = p.write::<u32>(st.cave_addr + 0x0C, 0);
                    for (addr, orig) in st.patches {
                        let _ = p.patch_code(addr, &orig);
                    }
                }
            }
            return Ok(());
        }

        let cave = self.ensure_black_whistle_hooks()?;
        let p = self.proc()?;
        let mode = self.team_mode.lock().clone();
        let _ = apply_black_whistle_sync_tick(&p, self.gameplay_ptr_addr, &self.cfg.stamina, &mode, cave);
        p.write::<u32>(cave + 0x04, u32::from(self.bw_no_cards))?;
        p.write::<u32>(cave + 0x08, u32::from(self.bw_no_fouls))?;
        p.write::<u32>(cave + 0x0C, u32::from(self.bw_opp_box_pk))?;
        self.black_whistle_flag.store(true, Ordering::Relaxed);
        self.ensure_worker()?;
        Ok(())
    }

    fn disable_all_black_whistle(&mut self) -> Result<()> {
        self.bw_no_cards = false;
        self.bw_no_fouls = false;
        self.bw_opp_box_pk = false;
        self.sync_black_whistle_flags()
    }

    pub fn set_bw_no_cards(&mut self, enable: bool) -> Result<String> {
        let _ = self.proc()?;
        self.bw_no_cards = enable;
        if let Err(e) = self.sync_black_whistle_flags() {
            self.bw_no_cards = !enable;
            return Err(e);
        }
        Ok(if enable {
            "🟨 黑哨已开启：我方犯规绝不吃牌（零黄牌/零红牌，对手犯规照常吃牌）".into()
        } else {
            "🟨 已关闭「我方犯规不吃牌」，恢复正常裁判出牌".into()
        })
    }

    pub fn set_bw_no_fouls(&mut self, enable: bool) -> Result<String> {
        let _ = self.proc()?;
        self.bw_no_fouls = enable;
        if let Err(e) = self.sync_black_whistle_flags() {
            self.bw_no_fouls = !enable;
            return Err(e);
        }
        Ok(if enable {
            "🙈 超级黑哨已开启：我方犯规彻底不吹哨（不判任意球/点球/不吃牌，对手犯规照常吹）".into()
        } else {
            "🙈 已关闭「我方犯规彻底不吹哨」，恢复正常判罚".into()
        })
    }

    pub fn set_bw_opp_box_pk(&mut self, enable: bool) -> Result<String> {
        let _ = self.proc()?;
        self.bw_opp_box_pk = enable;
        if let Err(e) = self.sync_black_whistle_flags() {
            self.bw_opp_box_pk = !enable;
            return Err(e);
        }
        Ok(if enable {
            "🎯 黑哨点球已开启：对手在对方禁区内稍有身体接触/伸脚即判我方点球（我方禁区正常防守）".into()
        } else {
            "🎯 已关闭「对面禁区内一碰就点球」，恢复正常禁区判罚".into()
        })
    }

    // ============================================================
    // 21. Cat 3: 内存 TDB 球员库加载与直改封装
    // ============================================================
    pub fn load_player_catalog(&self) -> Result<PlayerCatalog> {
        let p = self.proc()?;
        PlayerCatalog::load(&p, &self.cfg)
    }

    pub fn is_catalog_stale(&self, catalog: &PlayerCatalog) -> bool {
        let Ok(p) = self.proc() else {
            return true;
        };
        catalog.is_stale(&p, &self.cfg)
    }

    pub fn write_tdb_player(
        &self,
        catalog: &mut PlayerCatalog,
        player_id: u32,
        patch: &DirectPlayerWrite,
    ) -> Result<String> {
        let p = self.proc()?;
        catalog.apply_write(&p, &self.cfg, player_id, patch)
    }

    pub fn restore_tdb_player(
        &self,
        catalog: &mut PlayerCatalog,
        player_id: u32,
    ) -> Result<(usize, String)> {
        let p = self.proc()?;
        catalog.restore_player(&p, player_id)
    }

    pub fn capture_tdb_snapshot(
        &self,
        catalog: &PlayerCatalog,
        player_id: u32,
    ) -> Result<(String, String, PlayerFieldSnapshot)> {
        let p = self.proc()?;
        catalog.capture_player_snapshot(&p, &self.cfg, player_id)
    }

    pub fn apply_tdb_snapshot(
        &self,
        catalog: &mut PlayerCatalog,
        player_id: u32,
        snap: &PlayerFieldSnapshot,
    ) -> Result<usize> {
        let p = self.proc()?;
        catalog.apply_player_snapshot(&p, &self.cfg, player_id, snap)
    }

    pub fn write_career_batch(
        &self,
        catalog: &mut PlayerCatalog,
        batch: &CareerBatchWrite,
        playstyles: &[u32],
        playstyles_plus: &[u32],
    ) -> Result<String> {
        let p = self.proc()?;
        catalog.apply_career_batch(&p, &self.cfg, batch, playstyles, playstyles_plus)
    }

    pub fn batch_transfer_tdb_players(
        &self,
        catalog: &mut PlayerCatalog,
        player_ids: &[u32],
        target_team_id: i32,
    ) -> Result<String> {
        let p = self.proc()?;
        catalog.batch_transfer_players(&p, player_ids, target_team_id)
    }

    pub fn undo_last_tdb_transfer(&self, catalog: &mut PlayerCatalog) -> Result<String> {
        let p = self.proc()?;
        catalog.undo_last_transfer_batch(&p)
    }

    pub fn rebuild_tdb_transfer_indexes(&self, catalog: &PlayerCatalog) -> Result<String> {
        let p = self.proc()?;
        catalog.rebuild_transfer_indexes(&p)
    }
}

impl Drop for Trainer {
    fn drop(&mut self) {
        self.detach();
    }
}

// CheckerGoalScored (FC27.exe+0x22955AB): 匹配后 +15 = 0x22955BA (6 字节 mov r12, rax; test rax, rax)
const GOAL_CHECKER_SIG: &str =
    "48 8B 88 E8 09 00 00 45 8B C5 E8 ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? 0F 84 A9 01 00 00 89 9F 04 16 00 00 8B D3";
const GOAL_CHECKER_ORIG: [u8; 6] = [0x4C, 0x8B, 0xE0, 0x48, 0x85, 0xC0];
const GOAL_CAVE_RVA: usize = 0x8C36580;

// 单边黑哨引擎 Hook (FC27.exe+0x8C36B00..0x8C36F80):
//   - CheckerFoul::Eval (0x1AB2E82): 我方犯规免吹 + 兜底清牌
//   - FoulJudge (0x6A309B4) & FoulFinalize call (0x1AB3428): 我方犯规绝不吃黄/红牌
//   - FoulEval (0x6A2E25D): 我方犯规提前返回 NoFoul + 对手禁区内一碰就点球
const BLACK_WHISTLE_CAVE_RVA: usize = 0x8C3_6B00;
const BW_EVAL_RVA: usize = 0x1AB_2E82;
const BW_EVAL_ORIG: [u8; 8] = [0x84, 0xC0, 0x0F, 0x84, 0x37, 0x01, 0x00, 0x00];
const BW_CARD_RVA: usize = 0x6A3_09B4;
const BW_CARD_ORIG: [u8; 7] = [0x80, 0xBE, 0x8A, 0x01, 0x00, 0x00, 0x00];
const BW_FIN_RVA: usize = 0x1AB_3428;
const BW_FIN_ORIG: [u8; 5] = [0xE8, 0x07, 0x48, 0x18, 0x05];
const BW_FOUL_RVA: usize = 0x6A2_E25D;
const BW_FOUL_ORIG: [u8; 11] = [0x44, 0x38, 0x7D, 0x67, 0x75, 0x11, 0xC4, 0xC1, 0x7A, 0x10, 0x06];
const BW_PRE_RVA: usize = 0x206_F2C3;
const BW_PRE_ORIG: [u8; 10] = [0xC5, 0x78, 0x2F, 0x0F, 0x0F, 0x86, 0x66, 0x03, 0x00, 0x00];

// 生涯模式随时续约合同补丁 (解除「无意进行合同谈判」白名单与 180 天冷却)
const CONTRACT_CAN_RENEG_RVA: usize = 0x7EC_AF90;
const CONTRACT_CAN_RENEG_ORIG: [u8; 7] = [0x48, 0x8B, 0xC4, 0x48, 0x89, 0x58, 0x08];
const CONTRACT_CAN_RENEG_PATCH: [u8; 7] = [0x31, 0xC0, 0xC3, 0x90, 0x90, 0x90, 0x90]; // xor eax, eax; ret
const CONTRACT_ALLOWED_RVA: usize = 0x7ED_D5CC;
const CONTRACT_ALLOWED_ORIG: [u8; 7] = [0x4C, 0x8B, 0x81, 0x68, 0x03, 0x00, 0x00];
const CONTRACT_ALLOWED_PATCH: [u8; 7] = [0xB0, 0x01, 0xC3, 0x90, 0x90, 0x90, 0x90]; // mov al, 1; ret
const CONTRACT_FLAG80_RVA: usize = 0x7F2_F2DF;
const CONTRACT_FLAG80_ORIG: [u8; 7] = [0x48, 0x81, 0x0F, 0x80, 0x00, 0x00, 0x00];
const CONTRACT_FLAG100_RVA: usize = 0x7F2_F442;
const CONTRACT_FLAG100_ORIG: [u8; 7] = [0x48, 0x81, 0x0F, 0x00, 0x01, 0x00, 0x00];
const NOP_7: [u8; 7] = [0x90; 7];

// 生涯模式全队比赛状态永远火热补丁 (PlayerFormManager::ComputeFormScore -> 100, ScoreToTier -> 5)
const PFM_COMPUTE_SCORE_RVA: usize = 0x7EA_0C78;
const PFM_COMPUTE_SCORE_ORIG: [u8; 8] = [0x48, 0x89, 0x5C, 0x24, 0x08, 0x45, 0x33, 0xD2];
const PFM_COMPUTE_SCORE_PATCH: [u8; 8] = [0xB8, 0x64, 0x00, 0x00, 0x00, 0xC3, 0x90, 0x90]; // mov eax, 100; ret
const PFM_SCORE_TO_TIER_RVA: usize = 0x7EA_3638;
const PFM_SCORE_TO_TIER_ORIG: [u8; 12] = [0x48, 0x89, 0x5C, 0x24, 0x08, 0x4C, 0x8D, 0x99, 0xF8, 0x01, 0x00, 0x00];
const PFM_SCORE_TO_TIER_PATCH: [u8; 12] = [0xB8, 0x05, 0x00, 0x00, 0x00, 0xC3, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]; // mov eax, 5; ret

// 生涯模式全维度士气与出场时间永久锁满 (PlayerMoraleManager 全部 7 处结算函数，原地返回 92 / 92.0f)
const PMM_ROLE_MORALE1_RVA: usize = 0x7DF_8220;
const PMM_PLAYTIME_MORALE_RVA: usize = 0x7DF_6D80;
const PMM_TEAM_PERF_RVA: usize = 0x7DF_86EC;
const PMM_PLAYER_PERF_RVA: usize = 0x7DF_75B0;
const PMM_CONTRACT_WAGE_RVA: usize = 0x7DF_8824;
const PMM_CONTRACT_LEN_RVA: usize = 0x7DF_5E48;
const PMM_OVERALL_MORALE_RVA: usize = 0x7DF_6430;
const PMM_ROLE_MORALE1_ORIG: [u8; 11] = [0x48, 0x89, 0x5C, 0x24, 0x08, 0x48, 0x8B, 0xD1, 0x4D, 0x85, 0xC9];
const PMM_PLAYTIME_MORALE_ORIG: [u8; 10] = [0x48, 0x89, 0x5C, 0x24, 0x08, 0x48, 0x89, 0x74, 0x24, 0x10];
const PMM_TEAM_PERF_ORIG: [u8; 10] = [0x48, 0x89, 0x5C, 0x24, 0x18, 0x48, 0x89, 0x54, 0x24, 0x10];
const PMM_PLAYER_PERF_ORIG: [u8; 10] = [0x48, 0x89, 0x5C, 0x24, 0x08, 0x48, 0x89, 0x6C, 0x24, 0x10];
const PMM_CONTRACT_WAGE_ORIG: [u8; 7] = [0x48, 0x8B, 0xC4, 0x48, 0x89, 0x58, 0x18];
const PMM_CONTRACT_LEN_ORIG: [u8; 7] = [0x4C, 0x8B, 0xDC, 0x49, 0x89, 0x5B, 0x10];
const PMM_OVERALL_MORALE_ORIG: [u8; 10] = [0x48, 0x89, 0x5C, 0x24, 0x18, 0x48, 0x89, 0x6C, 0x24, 0x20];
const PMM_RET_92_10: [u8; 10] = [0xB8, 0x00, 0x00, 0xB8, 0x42, 0xC5, 0xF9, 0x6E, 0xC0, 0xC3];
const PMM_RET_92_11: [u8; 11] = [0xB8, 0x00, 0x00, 0xB8, 0x42, 0xC5, 0xF9, 0x6E, 0xC0, 0xC3, 0x90];
const PMM_RET_I32_92_7: [u8; 7] = [0xB8, 0x5C, 0x00, 0x00, 0x00, 0xC3, 0x90];
const PMM_RET_I32_92_10: [u8; 10] = [0xB8, 0x5C, 0x00, 0x00, 0x00, 0xC3, 0x90, 0x90, 0x90, 0x90];

fn pmm_pillar_spec(pillar: MoralePillar) -> (usize, &'static [u8], &'static [u8]) {
    match pillar {
        MoralePillar::TeamPerf => (PMM_TEAM_PERF_RVA, &PMM_TEAM_PERF_ORIG, &PMM_RET_I32_92_10),
        MoralePillar::PlayerPerf => (PMM_PLAYER_PERF_RVA, &PMM_PLAYER_PERF_ORIG, &PMM_RET_I32_92_10),
        MoralePillar::ContractWage => (PMM_CONTRACT_WAGE_RVA, &PMM_CONTRACT_WAGE_ORIG, &PMM_RET_I32_92_7),
        MoralePillar::ContractLen => (PMM_CONTRACT_LEN_RVA, &PMM_CONTRACT_LEN_ORIG, &PMM_RET_I32_92_7),
        MoralePillar::SquadRole => (PMM_ROLE_MORALE1_RVA, &PMM_ROLE_MORALE1_ORIG, &PMM_RET_92_11),
        MoralePillar::PlayTime => (PMM_PLAYTIME_MORALE_RVA, &PMM_PLAYTIME_MORALE_ORIG, &PMM_RET_92_10),
        MoralePillar::Overall => (PMM_OVERALL_MORALE_RVA, &PMM_OVERALL_MORALE_ORIG, &PMM_RET_I32_92_10),
    }
}

// Bus_1bb9090 (FC27.exe+0x1BB9090): 替补席人数(0x9A) & 换人窗口总数(0x9B) 全模式消息拦截
const BUS_HOOK_SIG: &str =
    "48 89 5C 24 08 57 48 83 EC 20 8B FA 48 8B D9 81 FA DD 00 00 00 75 32 8B 41 2C 41 89 00 83 7B 28";
const BUS_HOOK_FALLBACK_RVA: usize = 0x1BB_9090;
const BUS_HOOK_ORIG: [u8; 5] = [0x48, 0x89, 0x5C, 0x24, 0x08];
const BUS_CAVE_RVA: usize = 0x8C3_6780;

// 生涯模式转会/自由球员签约限制解除 Hook (FC27.exe+0x8C36880..0x8C36940)
const TRANSFER_CAVE_RVA: usize = 0x8C3_6880;
const EVAL_BUY_SIG: &str = "FF 50 48 49 8B D6 44 8B E8 E8 3D 20 00 00 44 8B CD 88 44 24 20";
const EVAL_BUY_FALLBACK_RVA: usize = 0x7F0_3C08;
const EVAL_BUY_ORIG: [u8; 6] = [0x49, 0x8B, 0xD6, 0x44, 0x8B, 0xE8];

const EVAL_PRE_SIG: &str = "FF 50 48 48 8B D3 44 8B F0 E8 C2 23 00 00 44 8B CE 88 44 24 20";
const EVAL_PRE_FALLBACK_RVA: usize = 0x7F0_3883;
const EVAL_PRE_ORIG: [u8; 6] = [0x48, 0x8B, 0xD3, 0x44, 0x8B, 0xF0];

const EVAL_LOAN_TOP_SIG: &str = "FF 50 48 8B E8 3B 47 58 74 04 3B C6 75 35 49 8B 8E 98 00 00 00";
const EVAL_LOAN_TOP_FALLBACK_RVA: usize = 0x7F0_3A61;
const EVAL_LOAN_TOP_ORIG: [u8; 11] = [0x8B, 0xE8, 0x3B, 0x47, 0x58, 0x74, 0x04, 0x3B, 0xC6, 0x75, 0x35];

const EVAL_LOAN_BODY_SIG: &str = "3B F5 75 18 49 8B 4E 48 48 8B 01 FF 50 08 8B 17 48 8B C8";
const EVAL_LOAN_BODY_FALLBACK_RVA: usize = 0x7F0_3AD3;
const EVAL_LOAN_BODY_ORIG: [u8; 8] = [0x3B, 0xF5, 0x75, 0x18, 0x49, 0x8B, 0x4E, 0x48];

const WILLING_SIG: &str = "FF 50 48 49 8B 4E 08 41 8B D5 8B E8 4C 8B 01 41 FF 50 18";
const WILLING_FALLBACK_RVA: usize = 0x7F0_0582;
const WILLING_ORIG: [u8; 9] = [0x49, 0x8B, 0x4E, 0x08, 0x41, 0x8B, 0xD5, 0x8B, 0xE8];

const CANBUY_CHAL_SIG: &str = "FF 50 10 84 C0 75 0A B8 12 00 00 00 E9 10 04 00 00";
const CANBUY_CHAL_FALLBACK_RVA: usize = 0x7EF_77C5;
const CANBUY_CHAL_ORIG: [u8; 2] = [0x75, 0x0A];
const CANBUY_BLK_ORIG: [u8; 2] = [0x74, 0x09];

// LOBEvaluator::Evaluate (0x7EF8BB8): 仅当买方 == 玩家球队时覆盖 breakdown+0x58 = 1000 (>=800 极高兴趣)
const LOB_INTEREST_SIG: &str = "8B 48 04 39 4E 08 75 40 48 63 0E 45 8B 85 90 29 00 00";
const LOB_INTEREST_FALLBACK_RVA: usize = 0x7EF_8BB8;
const LOB_INTEREST_ORIG: [u8; 10] = [0x48, 0x63, 0x0E, 0x45, 0x8B, 0x85, 0x90, 0x29, 0x00, 0x00];
const LOB_INTEREST_PATCH: [u8; 10] = [0x41, 0xC7, 0x46, 0x58, 0xE8, 0x03, 0x00, 0x00, 0xEB, 0x36];

// 生涯模式球队人数上限扩充 (52 -> 200) + GetTeamPlayerAt 防越界 Hook (FC27.exe+0x8C36980..0x8C369D0)
const SQUAD_CAP_CAVE_RVA: usize = 0x8C3_6980;
const SQUAD_CAP_LOADER_SIG: &str =
    "E8 B8 27 F2 F8 48 8D 15 99 65 50 03 89 47 58 48 8B CB E8 A6 27 F2 F8";
const SQUAD_CAP_LOADER_FALLBACK_RVA: usize = 0x7BD_5617;
const SQUAD_CAP_LOADER_ORIG: [u8; 6] = [0x89, 0x47, 0x58, 0x48, 0x8B, 0xCB];

const TEAM_PLAYER_AT_SIG: &str =
    "E8 87 24 00 00 84 C0 74 1D 44 8D 4B FF 44 8B C6 49 8B D6 E8 28 07 00 00";
const TEAM_PLAYER_AT_FALLBACK_RVA: usize = 0x7B6_5929;
const TEAM_PLAYER_AT_ORIG: [u8; 8] = [0x84, 0xC0, 0x74, 0x1D, 0x44, 0x8D, 0x4B, 0xFF];

// 生涯模式雇佣教练不限数量 (FC27.exe+0x8C36A00..0x8C36A40)
const COACH_SLOTS_CAVE_RVA: usize = 0x8C3_6A00;
const COACH_HIRE_CHK_SIG: &str = "3B 85 60 06 00 00 0F 8D FF 02 00 00 48 8D 85 18 04 00 00";
const COACH_HIRE_CHK_FALLBACK_RVA: usize = 0x7C2_BCAF;
const COACH_HIRE_CHK_ORIG: [u8; 6] = [0x0F, 0x8D, 0xFF, 0x02, 0x00, 0x00];

const COACH_CALC_SIG: &str = "7F 03 03 47 5C 48 83 C2 08 49 3B D0 75 EF 48 8B 5C 24 30 48 83 C4 20 5F C3";
const COACH_CALC_FALLBACK_RVA: usize = 0x7C2_345E;
const COACH_CALC_ORIG: [u8; 5] = [0x48, 0x8B, 0x5C, 0x24, 0x30];

const COACH_MAX_LOAD_SIG: &str =
    "48 8D 15 E0 37 51 03 89 85 D4 01 00 00 48 8B CF E8 6A 3F F2 F8 48 8D 15 2B 38 51 03 89 85 D8 01 00 00";
const COACH_MAX_LOAD_FALLBACK_RVA: usize = 0x7BD_3E65;
const COACH_MAX_LOAD_ORIG: [u8; 6] = [0x89, 0x85, 0xD8, 0x01, 0x00, 0x00];

// 生涯模式教练市场全员 5★ (FC27.exe+0x8C36A40..0x8C36A88)
const COACH_5STAR_CAVE_RVA: usize = 0x8C3_6A40;
const COACH_GEN_SIG: &str =
    "48 8B 8D A0 00 00 00 48 33 CC E8 DE 22 F9 FA 48 81 C4 B0 01 00 00 41 5E 5F 5E 5B 5D C3";
const COACH_GEN_FALLBACK_RVA: usize = 0x7C1_8EE3;
const COACH_GEN_ORIG: [u8; 7] = [0x48, 0x8B, 0x8D, 0xA0, 0x00, 0x00, 0x00];

// 生涯模式转会名单/全球员瞬间探查完毕 (FC27.exe+0x8C36A90..0x8C36AB0)
const INSTANT_SCOUT_CAVE_RVA: usize = 0x8C3_6A90;
const SCOUT_KNOW_SIG: &str = "C5 FA 10 1D B5 65 8C 01 49 8B D8 BE 02 00 00 00 45 8B 40 34";
const SCOUT_KNOW_FALLBACK_RVA: usize = 0x7EA_6DDE;
const SCOUT_KNOW_ORIG: [u8; 5] = [0xBE, 0x02, 0x00, 0x00, 0x00];

const SCOUT_CACHE_SIG: &str = "44 89 7D 98 44 38 A9 A0 07 00 00 74 2F 8B 89 80 07 00 00 33 D2";
const SCOUT_CACHE_FALLBACK_RVA: usize = 0x7EA_973B;
const SCOUT_CACHE_ORIG: [u8; 2] = [0x74, 0x2F];

const SCOUT_GETK_SIG: &str =
    "E8 09 8A C5 FA 3B C3 0F 85 22 01 00 00 E8 4C A8 C4 F8 45 33 FF 84 C0 0F 85 12 01 00 00";
const SCOUT_GETK_FALLBACK_RVA: usize = 0x7EA_D5ED;
const SCOUT_GETK_ORIG: [u8; 6] = [0x0F, 0x85, 0x22, 0x01, 0x00, 0x00];

// SubSys (*(mg+0xF88) + team*0x39F0) 换人限制 8 处核心计数偏移
const SUB_COUNTER_OFFS: [usize; 8] = [
    0x14CC, // remaining subs UI mirror
    0x1934, // RemainingSubs
    0x1938, // AvailableSubs
    0x1984, // MaxSubs
    0x1DEC, // PendingRemainingSubs
    0x1DF0, // RemainingSubWindows
    0x4674, // SubsUsed
    0x467C, // MaxSubsCap
];

fn apply_unlimited_subs_tick(
    p: &GameProcess,
    mg_ptr_addr: usize,
    cfg: &StaminaCfg,
    mode: &str,
    sub_bk_arc: &Arc<Mutex<HashMap<usize, [i32; 8]>>>,
) -> Result<()> {
    let mg = get_match_gameplay(p, mg_ptr_addr)?;
    let sub_sys: u64 = p.read(mg + 0xF88)?;
    if !is_valid_ptr(sub_sys) {
        bail!("SubstitutionSystem 未初始化");
    }
    let mut teams = match get_player_manager(p, mg) {
        Ok(pm) => detect_target_teams(p, mg, pm, cfg, mode),
        Err(_) => Vec::new(),
    };
    if teams.is_empty() {
        teams = vec![0, 1];
    }
    let mut bk = sub_bk_arc.lock();
    for t in teams {
        if t > 1 {
            continue;
        }
        let tb = sub_sys as usize + t as usize * 0x39F0;
        if !bk.contains_key(&tb) {
            let mut orig = [0i32; 8];
            let mut sane = true;
            for (i, &off) in SUB_COUNTER_OFFS.iter().enumerate() {
                let v = p.read::<i32>(tb + off).unwrap_or(-1);
                if !(-1..=200).contains(&v) {
                    sane = false;
                    break;
                }
                orig[i] = v;
            }
            if sane {
                bk.insert(tb, orig);
            }
        }
        // 仅在剩余次数低于 50 时自动补满至 99，确保暂停换人菜单连续排多名替补时 99->98->97 平滑递减不闪烁
        for &off in &SUB_COUNTER_OFFS[0..6] {
            if let Ok(cur) = p.read::<i32>(tb + off) {
                if cur < 50 {
                    let _ = p.write::<i32>(tb + off, 99);
                }
            }
        }
        if let Ok(used) = p.read::<i32>(tb + 0x4674) {
            if used >= 10 {
                let _ = p.write::<i32>(tb + 0x4674, 0);
            }
        }
        if let Ok(cap) = p.read::<i32>(tb + 0x467C) {
            if cap < 50 {
                let _ = p.write::<i32>(tb + 0x467C, 99);
            }
        }
    }
    Ok(())
}

fn restore_sub_backup(p: &GameProcess, sub_bk_arc: &Arc<Mutex<HashMap<usize, [i32; 8]>>>) {
    let mut bk = sub_bk_arc.lock();
    for (tb, orig) in bk.drain() {
        for (i, &off) in SUB_COUNTER_OFFS.iter().enumerate() {
            let _ = p.write::<i32>(tb + off, orig[i]);
        }
    }
}

/// 50ms 后台同步：将当前比赛我方队侧 (0=主队, 1=客队) 实时同步给黑哨 Hook 控制块
fn apply_black_whistle_sync_tick(
    p: &GameProcess,
    mg_ptr_addr: usize,
    cfg: &StaminaCfg,
    mode: &str,
    cave_addr: usize,
) -> Result<()> {
    let side: u32 = match mode {
        "home" => 0,
        "away" => 1,
        _ => {
            if let Ok(mg) = get_match_gameplay(p, mg_ptr_addr) {
                if let Ok(pm) = get_player_manager(p, mg) {
                    let teams = detect_target_teams(p, mg, pm, cfg, mode);
                    if teams.as_slice() == [1] {
                        1
                    } else {
                        0
                    }
                } else {
                    0
                }
            } else {
                0
            }
        }
    };
    p.write::<u32>(cave_addr, side)?;
    Ok(())
}

/// 50ms 后台同步：在比赛中持续强制激活我方 TeamTactics.TeamPress (+0x7A0=1, +0x79C=1.0, +0x798>=0)
/// 与 DebugFlags+0xE80=1 (lxSetAiAllowAutoTackleOverride)，换场/重开球依然自动生效且不强化对手
fn apply_mad_dog_press_tick(p: &GameProcess, mg_ptr_addr: usize, cfg: &StaminaCfg, mode: &str) -> Result<()> {
    let mg = get_match_gameplay(p, mg_ptr_addr)?;
    if let Ok(dbg) = get_debug_flags(p, mg_ptr_addr) {
        let _ = p.write::<u8>(dbg + 0xE80, 1);
    }
    let tm = p.read::<u64>(mg + 0xA10)?;
    if !is_valid_ptr(tm) {
        bail!("TeamManager 为空");
    }
    let teams_arr = p.read::<u64>(tm as usize + 0x38)?;
    if !is_valid_ptr(teams_arr) {
        bail!("teams_arr 为空");
    }
    let our_teams = match get_player_manager(p, mg) {
        Ok(pm) => detect_target_teams(p, mg, pm, cfg, mode),
        Err(_) => Vec::new(),
    };
    for side in our_teams {
        if side > 1 {
            continue;
        }
        let Ok(team) = p.read::<u64>(teams_arr as usize + side as usize * 8) else { continue };
        if !is_valid_ptr(team) {
            continue;
        }
        let Ok(tt) = p.read::<u64>(team as usize + 0x17B0) else { continue };
        if !is_valid_ptr(tt) {
            continue;
        }
        if p.read::<i32>(tt as usize + 0x500).unwrap_or(-1) != side as i32 {
            continue;
        }
        if p.read::<i32>(tt as usize + 0x798).unwrap_or(-1) < 0 {
            let _ = p.write::<i32>(tt as usize + 0x798, 0);
        }
        let _ = p.write::<f32>(tt as usize + 0x79C, 1.0);
        let _ = p.write::<i32>(tt as usize + 0x7A0, 1);
    }
    Ok(())
}

fn clear_mad_dog_team_press(p: &GameProcess, mg_ptr_addr: usize, cfg: &StaminaCfg, mode: &str) -> Result<()> {
    let mg = get_match_gameplay(p, mg_ptr_addr)?;
    let tm = p.read::<u64>(mg + 0xA10)?;
    if !is_valid_ptr(tm) {
        return Ok(());
    }
    let teams_arr = p.read::<u64>(tm as usize + 0x38)?;
    if !is_valid_ptr(teams_arr) {
        return Ok(());
    }
    let our_teams = match get_player_manager(p, mg) {
        Ok(pm) => detect_target_teams(p, mg, pm, cfg, mode),
        Err(_) => vec![0, 1],
    };
    for side in our_teams {
        if side > 1 {
            continue;
        }
        let Ok(team) = p.read::<u64>(teams_arr as usize + side as usize * 8) else { continue };
        if !is_valid_ptr(team) {
            continue;
        }
        let Ok(tt) = p.read::<u64>(team as usize + 0x17B0) else { continue };
        if !is_valid_ptr(tt) || p.read::<i32>(tt as usize + 0x500).unwrap_or(-1) != side as i32 {
            continue;
        }
        let _ = p.write::<i32>(tt as usize + 0x7A0, 0);
        let _ = p.write::<i32>(tt as usize + 0x798, -1);
    }
    Ok(())
}

// ============================================================
// 底层辅助函数
// ============================================================
struct LivePlayer {
    player: usize,
    fatigue: usize,
    pdata: usize,
}

pub fn resolve_gameplay_ptr(p: &GameProcess, cfg: &Config) -> usize {
    if !cfg.gameplay.signature.trim().is_empty() {
        if let Ok(hit) = p.aob_scan(&cfg.gameplay.signature) {
            // AOB: `48 89 5E 10 48 8D 0D ?? ?? ?? ?? 48 89 1D ?? ?? ?? ??`
            // `48 89 1D disp32` 位于 hit + 11，目标为 g_MatchGameplay (0xC38B018)
            if let Ok(target) = p.read_rip_target(hit + 11, 3, 7) {
                if target > p.module_base && target < p.module_base + p.module_size {
                    return target;
                }
            }
        }
    }
    p.module_base + cfg.gameplay.fallback_offset as usize
}

fn parse_hex_bytes(s: &str) -> Result<Vec<u8>> {
    let out: Result<Vec<u8>> = s
        .split_whitespace()
        .map(|t| u8::from_str_radix(t, 16).map_err(|_| anyhow!("无效十六进制字节: {t}")))
        .collect();
    let v = out?;
    if v.is_empty() {
        bail!("patch_bytes 不能为空");
    }
    Ok(v)
}

fn is_valid_ptr(v: u64) -> bool {
    v >= 0x10000 && v < 0x0000_7FFF_FFFF_0000 && (v & 7) == 0
}

fn is_valid_ptr4(v: u64) -> bool {
    v >= 0x10000 && v < 0x0000_7FFF_FFFF_0000 && (v & 3) == 0
}

/// 读取当前活跃的 MatchGameplay* (FC27.exe + 0xC38B018，所有正式比赛实时有效)
fn get_match_gameplay(p: &GameProcess, mg_ptr_addr: usize) -> Result<usize> {
    if mg_ptr_addr == 0 {
        bail!("未定位到 g_MatchGameplay");
    }
    let mg: u64 = p.read(mg_ptr_addr)?;
    if !is_valid_ptr(mg) {
        bail!("当前未进入比赛 (g_MatchGameplay 为空)");
    }
    Ok(mg as usize)
}

fn get_match_clock(p: &GameProcess, mg_ptr_addr: usize) -> Result<usize> {
    let mg = get_match_gameplay(p, mg_ptr_addr)?;
    let clock: u64 = p.read(mg + 0xEC8)?;
    if !is_valid_ptr(clock) {
        bail!("当前未进入比赛 (MatchClock 为空)");
    }
    Ok(clock as usize)
}

fn get_match_rules(p: &GameProcess, mg_ptr_addr: usize) -> Result<usize> {
    let mg = get_match_gameplay(p, mg_ptr_addr)?;
    let rules: u64 = p.read(mg + 0xEE8)?;
    if !is_valid_ptr(rules) {
        bail!("MatchRules 为空 (未进入比赛)");
    }
    Ok(rules as usize)
}

fn get_debug_flags(p: &GameProcess, mg_ptr_addr: usize) -> Result<usize> {
    let mg = get_match_gameplay(p, mg_ptr_addr)?;
    let dbg: u64 = p.read(mg + 0xA90)?;
    if !is_valid_ptr(dbg) {
        bail!("DebugFlags 为空 (请确认已进入比赛)");
    }
    Ok(dbg as usize)
}

fn get_match_data(p: &GameProcess, mg_ptr_addr: usize) -> Result<usize> {
    let mg = get_match_gameplay(p, mg_ptr_addr)?;
    let md: u64 = p.read(mg + 0xA60)?;
    if !is_valid_ptr(md) {
        bail!("MatchData 为空 (未进入比赛)");
    }
    Ok(md as usize)
}

/// 通过 mg -> +0xB48 (holder) -> *holder (MatchWorld) -> +0xD278 获取内嵌的 PlayerManager
fn get_player_manager(p: &GameProcess, mg: usize) -> Result<usize> {
    let holder: u64 = p.read(mg + 0xB48)?;
    if !is_valid_ptr(holder) {
        bail!("MatchWorld holder 为空");
    }
    let world: u64 = p.read(holder as usize)?;
    if !is_valid_ptr(world) {
        bail!("MatchWorld 为空");
    }
    Ok(world as usize + 0xD278)
}

fn get_score_table(p: &GameProcess, rules: usize) -> Result<usize> {
    let s0: u64 = p.read(rules + 0xBD8)?;
    if !is_valid_ptr(s0) {
        bail!("比分对象未就绪");
    }
    let s1: u64 = p.read(s0 as usize + 0xF68)?;
    if !is_valid_ptr(s1) {
        bail!("比分统计未就绪");
    }
    let tbl: u64 = p.read(s1 as usize + 0x38FE0)?;
    if !is_valid_ptr(tbl) {
        bail!("比分表为空");
    }
    Ok(tbl as usize)
}

fn read_team_score(p: &GameProcess, score_tbl: usize, team: u32) -> i32 {
    // 0x21470dc / 0x6aee650 / HUD ScoreClock 使用 [team + 0x226B0] + [opp + 0x226B8]
    let opp = if team == 0 { 1 } else { 0 };
    let goals: i32 = p.read(score_tbl + team as usize * 0x238F8 + 0x226B0).unwrap_or(0);
    let opp_own_goals: i32 = p.read(score_tbl + opp as usize * 0x238F8 + 0x226B8).unwrap_or(0);
    goals.saturating_add(opp_own_goals)
}

/// 定位 FC 27 全局调优开关 `DisableFatigueOnControlledPlayer` (0x19C8C57: [0xC377010] -> [0] -> [+8] -> [+0x168]&~4 -> [+0x20]&~4 -> +0x101)
fn resolve_disable_ctrl_fatigue_flag(p: &GameProcess) -> Option<usize> {
    let g = p.read::<u64>(p.module_base + 0xC377010).ok().filter(|&v| is_valid_ptr(v))?;
    let p1 = p.read::<u64>(g as usize).ok().filter(|&v| is_valid_ptr(v))?;
    let p2 = p.read::<u64>(p1 as usize + 0x08).ok().filter(|&v| is_valid_ptr(v))?;
    let p168 = p.read::<u64>(p2 as usize + 0x168).ok()? & !4;
    if !is_valid_ptr(p168) {
        return None;
    }
    let p20 = p.read::<u64>(p168 as usize + 0x20).ok()? & !4;
    if !is_valid_ptr(p20) {
        return None;
    }
    Some(p20 as usize + 0x101)
}

/// 参与对手 0 体力体能衰减的 6 项运动属性索引 (对应 PlayerFatigue + 0x678 / +0x120)
const OPP_ATHLETIC_IDX: [usize; 6] = [0, 1, 14, 15, 16, 26]; // accel, sprint, agility, balance, reactions, stamina

fn restore_opp_athletic_backup(p: &GameProcess, bk_arc: &Arc<Mutex<HashMap<usize, [f32; 6]>>>) {
    let mut bk = bk_arc.lock();
    for (fatigue, orig) in bk.drain() {
        for (k, &idx) in OPP_ATHLETIC_IDX.iter().enumerate() {
            let _ = p.write::<f32>(fatigue + 0x678 + idx * 4, orig[k]);
            let _ = p.write::<f32>(fatigue + 0x120 + idx * 4, orig[k]);
        }
        let _ = p.write::<u8>(fatigue + 0xB4, 0);
        let _ = p.write::<f32>(fatigue + 0x230, 0.0);
        let _ = p.write::<u8>(fatigue + 0x249, 0);
    }
}

fn resolve_skill_sync_addr(p: &GameProcess, player: usize) -> Option<usize> {
    let a = p.read::<u64>(player + 0x98).ok().filter(|&v| is_valid_ptr(v))?;
    let b = p.read::<u64>(a as usize + 0x20).ok().filter(|&v| is_valid_ptr(v))?;
    let c = p.read::<u64>(b as usize + 0xB68).ok().filter(|&v| is_valid_ptr(v))?;
    let d = p.read::<u64>(c as usize + 0xF8).ok().filter(|&v| is_valid_ptr(v))?;
    // 0x6d98020: [d+0x48] 指向 ANT 动画黑板内的 int32 字段 (4 字节对齐，例如 0x8C83D654)
    let e = p.read::<u64>(d as usize + 0x48).ok().filter(|&v| is_valid_ptr4(v))?;
    Some(e as usize)
}

/// 自动识别人类操控球队：通过 UserManager (mg+0xFE8 -> active_users +0xA50..+0xA58)
/// 实机多场主客场验证：
///   - 人类 User：+0x864 (is_ai) == 0 且 +0x86C (controller_idx) >= 0；CPU User：+0x864 == 1 且 +0x86C == -2
///   - 注意：+0x83C 是 is_human 标记 (人类恒为 1、CPU 恒为 0)，绝对不是主客队编号！
///   - 真正的主客队阵营通过人类 User 当前操控的球员指针 *(User + 0x1710) (备选 +0x1E90)
///     -> PlayerFatigue (+player_fatigue_off) -> PlayerData (+0x18) -> side (+0x0C: 0=主队, 1=客队) 精确读取，
///     无论玩家在主队还是客队都 100% 准确不会反！
fn detect_target_teams(p: &GameProcess, mg: usize, _player_mgr: usize, cfg: &StaminaCfg, mode: &str) -> Vec<u32> {
    match mode {
        "home" => return vec![0],
        "away" => return vec![1],
        "both" => return vec![0, 1],
        _ => {}
    }
    let mut human = Vec::new();
    if let Ok(umgr) = p.read::<u64>(mg + 0xFE8) {
        if is_valid_ptr(umgr) {
            if let (Ok(ub), Ok(ue)) = (
                p.read::<u64>(umgr as usize + 0xA50),
                p.read::<u64>(umgr as usize + 0xA58),
            ) {
                if is_valid_ptr(ub) && ue > ub && (ue - ub) <= 64 * 8 {
                    let cnt = ((ue - ub) / 8) as usize;
                    for i in 0..cnt {
                        let Ok(u) = p.read::<u64>(ub as usize + i * 8) else { continue };
                        if !is_valid_ptr(u) {
                            continue;
                        }
                        let is_ai: i32 = p.read(u as usize + 0x864).unwrap_or(1);
                        let ctrl_idx: i32 = p.read(u as usize + 0x86C).unwrap_or(-2);
                        if is_ai != 0 || ctrl_idx < 0 {
                            continue;
                        }
                        // 从当前受控球员 (User + 0x1710 / 备选 +0x1E90) 的 PlayerData + 0x0C 读取精确主客队 (0/1)
                        let mut side_opt: Option<u32> = None;
                        for pl_off in [0x1710usize, 0x1E90usize] {
                            let pl = p.read::<u64>(u as usize + pl_off).unwrap_or(0);
                            if !is_valid_ptr(pl) {
                                continue;
                            }
                            let fat = p.read::<u64>(pl as usize + cfg.player_fatigue_off as usize).unwrap_or(0);
                            if !is_valid_ptr(fat) {
                                continue;
                            }
                            let pd = p.read::<u64>(fat as usize + 0x18).unwrap_or(0);
                            if !is_valid_ptr(pd) {
                                continue;
                            }
                            let side: i32 = p.read(pd as usize + 0x0C).unwrap_or(-1);
                            if side == 0 || side == 1 {
                                side_opt = Some(side as u32);
                                break;
                            }
                        }
                        // 若过场/开球前受控球员指针暂为空，回退到 User + 0x1704 (0=主队, 1=客队)
                        if side_opt.is_none() {
                            let s: i32 = p.read(u as usize + 0x1704).unwrap_or(-1);
                            if s == 0 || s == 1 {
                                side_opt = Some(s as u32);
                            }
                        }
                        if let Some(s) = side_opt {
                            if !human.contains(&s) {
                                human.push(s);
                            }
                        }
                    }
                }
            }
        }
    }
    human.sort_unstable();
    human
}

fn collect_team_players(
    p: &GameProcess,
    player_mgr: usize,
    match_clock: u64,
    team: u32,
    cfg: &StaminaCfg,
) -> Vec<LivePlayer> {
    let mut out = Vec::new();
    let vec_addr = player_mgr + cfg.player_list_offset as usize + team as usize * cfg.team_list_stride as usize;
    let (Ok(begin), Ok(end)) = (p.read::<u64>(vec_addr), p.read::<u64>(vec_addr + 8)) else {
        return out;
    };
    if !is_valid_ptr(begin) || end <= begin || end - begin > 32 * 8 {
        return out;
    }
    let count = ((end - begin) / 8) as usize;
    for i in 0..count {
        let Ok(player) = p.read::<u64>(begin as usize + i * 8) else { continue };
        if !is_valid_ptr(player) {
            continue;
        }
        let Ok(fatigue) = p.read::<u64>(player as usize + cfg.player_fatigue_off as usize) else { continue };
        if !is_valid_ptr(fatigue) {
            continue;
        }
        // 已在 PlayerFatigue::Update (0x1448C4A) 验证：MatchClock 位于 PlayerFatigue + 0x08
        if let Ok(fclk) = p.read::<u64>(fatigue as usize + 0x08) {
            if fclk != match_clock {
                continue;
            }
        }
        let lt: f32 = p.read(fatigue as usize + cfg.long_fatigue_off as usize).unwrap_or(-1.0);
        let st: f32 = p.read(fatigue as usize + cfg.short_fatigue_off as usize).unwrap_or(-1.0);
        if !(0.0..=1.5).contains(&lt) || !(0.0..=1.5).contains(&st) {
            continue;
        }
        let pdata = p.read::<u64>(fatigue as usize + 0x18).unwrap_or(0);
        if !is_valid_ptr(pdata) {
            continue;
        }
        out.push(LivePlayer {
            player: player as usize,
            fatigue: fatigue as usize,
            pdata: pdata as usize,
        });
    }
    out
}

fn collect_our_players(p: &GameProcess, mg_ptr_addr: usize, cfg: &StaminaCfg, mode: &str) -> Result<Vec<LivePlayer>> {
    let mg = get_match_gameplay(p, mg_ptr_addr)?;
    let clock = get_match_clock(p, mg_ptr_addr)? as u64;
    let player_mgr = get_player_manager(p, mg)?;
    let teams = detect_target_teams(p, mg, player_mgr, cfg, mode);
    let mut all = Vec::new();
    for t in teams {
        all.extend(collect_team_players(p, player_mgr, clock, t, cfg));
    }
    Ok(all)
}

fn apply_stamina_tick(
    p: &GameProcess,
    mg_ptr_addr: usize,
    cfg: &StaminaCfg,
    mode: &str,
    refill_our: bool,
    drain_opp: bool,
    opp_bk_arc: &Arc<Mutex<HashMap<usize, [f32; 6]>>>,
) -> Result<()> {
    let mg = get_match_gameplay(p, mg_ptr_addr)?;
    let clock = get_match_clock(p, mg_ptr_addr)? as u64;
    let player_mgr = get_player_manager(p, mg)?;
    let our_teams = detect_target_teams(p, mg, player_mgr, cfg, mode);
    if refill_our {
        for &t in &our_teams {
            for pl in collect_team_players(p, player_mgr, clock, t, cfg) {
                // 0x116354B: 清除生涯赛前疲劳底线 (pdata+0x14)
                let _ = p.write::<i32>(pl.pdata + 0x14, 0);
                // 0x1163564: 开启引擎原生禁用体力消耗开关 (PlayerFatigue+0xB4 = 1)
                let _ = p.write::<u8>(pl.fatigue + 0xB4, 1);
                let _ = p.write::<f32>(pl.fatigue + cfg.long_fatigue_off as usize, 0.0);
                let _ = p.write::<f32>(pl.fatigue + cfg.short_fatigue_off as usize, 0.0);
                let _ = p.write::<f32>(pl.fatigue + 0x230, 0.0);
                let _ = p.write::<u8>(pl.fatigue + 0x249, 0);
            }
        }
    }
    if drain_opp && !our_teams.is_empty() {
        let mut bk = opp_bk_arc.lock();
        for t in 0..2u32 {
            if !our_teams.contains(&t) {
                for pl in collect_team_players(p, player_mgr, clock, t, cfg) {
                    // 0x1163564: 开启 +0xB4=1 冻结引擎自动回体，避免 50ms 轮询间 st 回弹造成额外交替闪烁；
                    // 0x116359B (0x19C8C18) 仍每帧正常执行疲劳惩罚
                    let _ = p.write::<u8>(pl.fatigue + 0xB4, 1);
                    let _ = p.write::<f32>(pl.fatigue + cfg.long_fatigue_off as usize, 1.0);
                    let _ = p.write::<f32>(pl.fatigue + cfg.short_fatigue_off as usize, 1.0);
                    let _ = p.write::<u8>(pl.fatigue + 0x249, 1);
                    // 0x1163973: 冲刺速度疲劳惩罚 (+0x230 = 1.0 压到引擎最低冲刺速度)
                    let _ = p.write::<f32>(pl.fatigue + 0x230, 1.0);
                    // 同步压低对手 6 项运动属性浮点 (0x19C8C55 每帧从 +0x678 复制到 +0x120)，确保竞技模式下对手真正跑不动
                    if !bk.contains_key(&pl.fatigue) {
                        let mut orig = [0.0f32; 6];
                        let mut valid = true;
                        for (k, &idx) in OPP_ATHLETIC_IDX.iter().enumerate() {
                            let fv: f32 = p.read(pl.fatigue + 0x678 + idx * 4).unwrap_or(-1.0);
                            if !(0.0..=1.2).contains(&fv) {
                                valid = false;
                                break;
                            }
                            orig[k] = fv;
                        }
                        if valid {
                            bk.insert(pl.fatigue, orig);
                        }
                    }
                    if bk.contains_key(&pl.fatigue) {
                        for &idx in &OPP_ATHLETIC_IDX {
                            let _ = p.write::<f32>(pl.fatigue + 0x678 + idx * 4, 0.15);
                            let _ = p.write::<f32>(pl.fatigue + 0x120 + idx * 4, 0.15);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn clear_disable_fatigue_flag(p: &GameProcess, mg_ptr_addr: usize, cfg: &StaminaCfg, mode: &str) -> Result<()> {
    let mg = get_match_gameplay(p, mg_ptr_addr)?;
    let clock = get_match_clock(p, mg_ptr_addr)? as u64;
    let player_mgr = get_player_manager(p, mg)?;
    for t in detect_target_teams(p, mg, player_mgr, cfg, mode) {
        for pl in collect_team_players(p, player_mgr, clock, t, cfg) {
            let _ = p.write::<u8>(pl.fatigue + 0xB4, 0);
        }
    }
    Ok(())
}

pub fn read_match_info_raw(p: &GameProcess, mg_ptr_addr: usize, cfg: &StaminaCfg, mode: &str) -> Option<MatchInfo> {
    let mg: u64 = p.read(mg_ptr_addr).ok()?;
    if !is_valid_ptr(mg) {
        return Some(MatchInfo {
            in_match: false,
            half: 0,
            display_seconds: 0.0,
            clock_speed: 1.0,
            home_score: 0,
            away_score: 0,
            human_teams: vec![],
            our_players: 0,
            opp_players: 0,
        });
    }
    let clock: u64 = p.read(mg as usize + 0xEC8).ok()?;
    if !is_valid_ptr(clock) {
        return Some(MatchInfo {
            in_match: false,
            half: 0,
            display_seconds: 0.0,
            clock_speed: 1.0,
            home_score: 0,
            away_score: 0,
            human_teams: vec![],
            our_players: 0,
            opp_players: 0,
        });
    }
    let raw_elapsed: f32 = p.read(clock as usize + 0x24).unwrap_or(0.0);
    let scale: f32 = p.read(clock as usize + 0x3C).unwrap_or(1.0);
    let half: u32 = p.read(clock as usize + 0x4C).unwrap_or(0);
    let clock_speed: f32 = p.read(clock as usize + 0x70).unwrap_or(1.0);
    let prev_sec = match half {
        0 => 0.0,
        1 => 45.0 * 60.0,
        2 => 90.0 * 60.0,
        3 => 105.0 * 60.0,
        _ => 120.0 * 60.0,
    };
    let display_seconds = prev_sec + (raw_elapsed / 60.0) * scale;

    let (mut home_score, mut away_score) = (0, 0);
    if let Ok(rules) = get_match_rules(p, mg_ptr_addr) {
        if let Ok(tbl) = get_score_table(p, rules) {
            home_score = read_team_score(p, tbl, 0);
            away_score = read_team_score(p, tbl, 1);
        }
    }

    let mut human_teams = Vec::new();
    let mut our_players = 0usize;
    let mut opp_players = 0usize;
    if let Ok(player_mgr) = get_player_manager(p, mg as usize) {
        human_teams = detect_target_teams(p, mg as usize, player_mgr, cfg, mode);
        for t in 0..2u32 {
            let n = collect_team_players(p, player_mgr, clock, t, cfg).len();
            if human_teams.contains(&t) {
                our_players += n;
            } else {
                opp_players += n;
            }
        }
    }

    Some(MatchInfo {
        in_match: true,
        half,
        display_seconds,
        clock_speed,
        home_score,
        away_score,
        human_teams,
        our_players,
        opp_players,
    })
}

/// 发出短提示音 (高音=开启，低音=关闭，用于全局快捷键反馈)
pub fn beep(high: bool) {
    std::thread::spawn(move || unsafe {
        use windows_sys::Win32::System::Diagnostics::Debug::Beep;
        Beep(if high { 880 } else { 520 }, 60);
    });
}

/// 轮询全局功能键 F1..F5 的边沿触发状态
pub struct HotkeyPoller {
    prev: [bool; 5],
}

impl HotkeyPoller {
    pub fn new() -> Self {
        Self { prev: [false; 5] }
    }

    /// 返回本次新按下的键序号 (1..=5 对应 F1..=F5)
    pub fn poll(&mut self) -> Vec<u8> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_F1, VK_F2, VK_F3, VK_F4, VK_F5,
        };
        let keys = [VK_F1, VK_F2, VK_F3, VK_F4, VK_F5];
        let mut fired = Vec::new();
        for (i, &vk) in keys.iter().enumerate() {
            let down = unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 };
            if down && !self.prev[i] {
                fired.push((i + 1) as u8);
            }
            self.prev[i] = down;
        }
        fired
    }
}
