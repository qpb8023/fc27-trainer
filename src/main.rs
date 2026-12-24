#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod debugwatch;
mod process;
mod scanner;
mod tdb;
mod trainer;

use config::{position_name, Config, PlaystyleDef, DIFFICULTY_LEVELS, POSITIONS};
use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, ClickEvent, Context, Div, ElementId, FocusHandle,
    KeyDownEvent, SharedString, Stateful, Window, WindowBounds, WindowOptions,
};
use std::collections::BTreeSet;
use std::time::Duration;
use tdb::{CareerBatchWrite, DirectPlayerWrite, PlayerCatalog, SavedEditsFile, FREE_AGENTS_TEAM_ID};
use trainer::{beep, HotkeyPoller, Trainer};

// ---------------- 配色 ----------------
const BG: u32 = 0x11141a;
const PANEL: u32 = 0x1b1f29;
const CARD: u32 = 0x222735;
const BTN: u32 = 0x2b3142;
const BTN_HOVER: u32 = 0x3b4359;
const ACCENT: u32 = 0x00c389; // FC 绿
const GOLD: u32 = 0xd9a738;
const DANGER: u32 = 0xd9534f;
const TEXT: u32 = 0xe8ebf2;
const DIM: u32 = 0x8b93a6;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Match,
    Browser,
    Player,
    Career,
    Log,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PositionFilterMode {
    All,
    Main,
    Alternate,
}

const POS_FILTER_GROUPS: &[(&str, &str, &[(&str, i32)])] = &[
    ("grp_def", "DEFENDERS 后防", &[("GK", 0), ("LB", 7), ("CB", 5), ("RB", 3)]),
    (
        "grp_mid",
        "MIDFIELDERS 中场",
        &[("CAM", 18), ("CM", 14), ("CDM", 10), ("RM", 12), ("LM", 16)],
    ),
    ("grp_att", "ATTACKERS 锋线", &[("ST", 25), ("RW", 23), ("LW", 27)]),
];

/// 将旧版位置 ID (LWB=8, RWB=2, CF=21) 归并到现代 12 位置 (LB=7, RB=3, ST=25)
#[inline]
fn normalize_filter_pos(pos_id: i32) -> i32 {
    match pos_id {
        8 => 7,
        2 => 3,
        21 => 25,
        other => other,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveInput {
    None,
    PlayerId,
    JumpMin,
    PlayerSearch,
    TeamSearch,
}

struct TrainerApp {
    focus: FocusHandle,
    tab: Tab,
    active_input: ActiveInput,
    trainer: Trainer,
    styles: Vec<PlaystyleDef>,
    log: Vec<SharedString>,
    match_status: SharedString,
    human_teams: Vec<u32>,
    cpu_difficulty: i32,
    hotkeys_enabled: bool,
    // 比赛页输入
    jump_min_str: String,
    // 内存球员库 (TDB)
    catalog: Option<PlayerCatalog>,
    search_query: String,
    only_career_team: bool,
    only_free_agents: bool,
    pos_filter_mode: PositionFilterMode,
    filter_positions: BTreeSet<i32>,
    search_results: Vec<usize>,
    transfer_selected: BTreeSet<u32>,
    team_search_query: String,
    target_team_id: Option<i32>,
    selected_player_label: SharedString,
    // 持久修改与原厂快照 (fc27_player_edits.toml)
    saved_edits: SavedEditsFile,
    pending_auto_reapply: bool,
    // 球员编辑页状态 (纯内存直改)
    player_id_str: String,
    sel_styles: BTreeSet<u32>,
    sel_styles_plus: BTreeSet<u32>,
    positions: Vec<i32>,
    append_positions: bool,
    form_val: i32, // 0..5 (teamplayerlinks.form)
    apply_form: bool,
    heal_clear_cards: bool,
    perm_5star: bool,
    perm_pot99: bool,
    perm_ovr99: bool,
    perm_all99: bool,
    perm_rejuv: bool,
    perm_roles_plusplus: bool,
    replace_playstyles_mem: bool,
    active_category: SharedString,
    // 生涯模式页状态 (纯内存直改)
    career: CareerBatchWrite,
}

impl TrainerApp {
    fn new(cfg: Config, cx: &mut Context<Self>) -> Self {
        let styles = cfg.playstyle_list();
        let focus = cx.focus_handle();
        let saved_edits = SavedEditsFile::load_from_disk();
        let pending_auto_reapply = saved_edits.auto_reapply && !saved_edits.players.is_empty();
        let mut init_log: Vec<SharedString> = vec![
            format!(
                "FC27 独立修改器 v{} 已就绪 (纯内存直改，零 Live Editor 依赖) — 仅限离线单机",
                env!("CARGO_PKG_VERSION")
            )
            .into(),
        ];
        if !saved_edits.players.is_empty() {
            init_log.push(
                format!(
                    "💾 已加载 {} 名球员的本地修改与原厂快照 (重启自动重应用：{})",
                    saved_edits.players.len(),
                    if saved_edits.auto_reapply { "开" } else { "关" }
                )
                .into(),
            );
        }

        // 后台轮询：每 120ms 检测全局快捷键 F1..F6，每 ~1s 刷新比赛与镜头状态，每 ~3s 尝试自动重应用持久修改
        cx.spawn(async move |this, cx| {
            let mut poller = HotkeyPoller::new();
            let mut tick = 0u32;
            loop {
                cx.background_executor().timer(Duration::from_millis(120)).await;
                let keys = poller.poll();
                tick = tick.wrapping_add(1);
                let need_refresh = tick % 8 == 0;
                let need_reapply_check = tick % 24 == 0;
                if keys.is_empty() && !need_refresh && !need_reapply_check {
                    continue;
                }
                let ok = this.update(cx, |app, cx| {
                    let mut changed = false;
                    if app.hotkeys_enabled && !keys.is_empty() {
                        for k in keys {
                            app.handle_hotkey(k);
                            changed = true;
                        }
                    }
                    if need_refresh && app.trainer.is_attached() {
                        app.refresh_match_status();
                        changed = true;
                    }
                    if need_reapply_check && app.pending_auto_reapply && app.trainer.is_attached() {
                        app.reapply_all_saved(true);
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            focus,
            tab: Tab::Match,
            active_input: ActiveInput::None,
            trainer: Trainer::new(cfg),
            styles,
            log: init_log,
            match_status: "未连接".into(),
            human_teams: Vec::new(),
            cpu_difficulty: -1,
            hotkeys_enabled: true,
            jump_min_str: "89".into(),
            catalog: None,
            search_query: String::new(),
            only_career_team: false,
            only_free_agents: false,
            pos_filter_mode: PositionFilterMode::All,
            filter_positions: BTreeSet::new(),
            search_results: Vec::new(),
            transfer_selected: BTreeSet::new(),
            team_search_query: String::new(),
            target_team_id: None,
            selected_player_label: "可在「内存球员库」中搜索并点选球员".into(),
            saved_edits,
            pending_auto_reapply,
            player_id_str: "0".into(),
            sel_styles: BTreeSet::new(),
            sel_styles_plus: BTreeSet::new(),
            positions: Vec::new(),
            append_positions: true,
            form_val: 5,
            apply_form: false,
            heal_clear_cards: false,
            perm_5star: false,
            perm_pot99: false,
            perm_ovr99: false,
            perm_all99: false,
            perm_rejuv: false,
            perm_roles_plusplus: false,
            replace_playstyles_mem: false,
            active_category: "全部".into(),
            career: CareerBatchWrite {
                team_max_form_and_heal: true,
                team_anti_aging: false,
                team_5star_all: false,
                team_roles_plusplus: false,
                team_potential_99: false,
                team_all_99: false,
                team_apply_playstyles: false,
                youth_potential_99: false,
                boost_club_rating: false,
            },
        }
    }

    fn handle_hotkey(&mut self, key: u8) {
        if !self.trainer.is_attached() {
            return;
        }
        match key {
            1 => {
                let next = !self.trainer.timer_frozen();
                let r = self.trainer.set_timer_frozen(next).map(|_| {
                    beep(next);
                    if next { "[F1] 比赛时间已冻结" } else { "[F1] 比赛时间已解冻" }
                });
                self.report(r);
            }
            2 => {
                let next = !self.trainer.infinite_stamina();
                let r = self.trainer.set_infinite_stamina(next).map(|_| {
                    beep(next);
                    if next { "[F2] 我方无限体力：开启" } else { "[F2] 我方无限体力：关闭" }
                });
                self.report(r);
            }
            3 => {
                let next = !self.trainer.opp_zero_stamina();
                let r = self.trainer.set_opp_zero_stamina(next).map(|_| {
                    beep(next);
                    if next { "[F3] 对手全员零体力：开启" } else { "[F3] 对手全员零体力：关闭" }
                });
                self.report(r);
            }
            4 => {
                let r = self.trainer.trigger_half_end().map(|m| {
                    beep(true);
                    format!("[F4] {m}")
                });
                self.report(r);
            }
            5 => {
                let next = !self.trainer.our_team_99();
                let r = self.trainer.set_our_team_99(next).map(|m| {
                    beep(next);
                    format!("[F5] {m}")
                });
                self.report(r);
            }
            6 => {
                let next = !self.trainer.no_rules_enabled();
                let r = self.trainer.set_no_rules(next).map(|m| {
                    beep(next);
                    format!("[F6] {m}")
                });
                self.report(r);
            }
            _ => {}
        }
        self.refresh_match_status();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.active_input == ActiveInput::None {
            return;
        }
        let key = ev.keystroke.key.as_str();
        let is_player_search = self.active_input == ActiveInput::PlayerSearch;
        let is_team_search = self.active_input == ActiveInput::TeamSearch;
        let is_text = is_player_search || is_team_search;

        if ev.keystroke.modifiers.control && key.eq_ignore_ascii_case("v") {
            if let Some(txt) = cx.read_from_clipboard().and_then(|c| c.text()) {
                if is_text {
                    let clean: String = txt.chars().filter(|c| !c.is_control()).take(40).collect();
                    if is_player_search {
                        self.search_query = clean;
                        self.run_catalog_search();
                    } else {
                        self.team_search_query = clean;
                    }
                    cx.notify();
                } else {
                    let digits: String = txt.chars().filter(|c| c.is_ascii_digit()).collect();
                    if !digits.is_empty() {
                        self.active_buf_mut().replace_range(.., &digits);
                        cx.notify();
                    }
                }
            }
            return;
        }
        match key {
            "backspace" => {
                if is_player_search {
                    self.search_query.pop();
                    self.run_catalog_search();
                } else if is_team_search {
                    self.team_search_query.pop();
                } else {
                    let b = self.active_buf_mut();
                    b.pop();
                    if b.is_empty() {
                        b.push('0');
                    }
                }
                cx.notify();
            }
            "escape" | "enter" => {
                self.active_input = ActiveInput::None;
                cx.notify();
            }
            "space" if is_text => {
                let buf = self.active_buf_mut();
                if buf.len() < 40 {
                    buf.push(' ');
                    if is_player_search {
                        self.run_catalog_search();
                    }
                    cx.notify();
                }
            }
            _ => {
                if let Some(ch) = ev.keystroke.key_char.as_deref().or(Some(key)) {
                    if is_text {
                        if ch.chars().count() == 1 && !ch.chars().any(|c| c.is_control()) {
                            let buf = self.active_buf_mut();
                            if buf.len() < 40 {
                                buf.push_str(ch);
                                if is_player_search {
                                    self.run_catalog_search();
                                }
                                cx.notify();
                            }
                        }
                    } else if ch.len() == 1 && ch.chars().all(|c| c.is_ascii_digit()) {
                        let max_len = match self.active_input {
                            ActiveInput::JumpMin => 3,
                            ActiveInput::PlayerId => 9,
                            ActiveInput::None | ActiveInput::PlayerSearch | ActiveInput::TeamSearch => 0,
                        };
                        let b = self.active_buf_mut();
                        if b == "0" {
                            b.clear();
                        }
                        if b.len() < max_len {
                            b.push_str(ch);
                        }
                        cx.notify();
                    }
                }
            }
        }
    }

    fn active_buf_mut(&mut self) -> &mut String {
        match self.active_input {
            ActiveInput::PlayerId => &mut self.player_id_str,
            ActiveInput::JumpMin => &mut self.jump_min_str,
            ActiveInput::PlayerSearch => &mut self.search_query,
            ActiveInput::TeamSearch => &mut self.team_search_query,
            ActiveInput::None => &mut self.player_id_str,
        }
    }

    fn player_id(&self) -> u32 {
        self.player_id_str.parse().unwrap_or(0)
    }

    fn ensure_catalog_loaded(&mut self) -> bool {
        if self.catalog.is_some() {
            return true;
        }
        match self.trainer.load_player_catalog() {
            Ok(cat) => {
                let cnt = cat.players.len();
                let tbls = cat.total_tables;
                if self.target_team_id.is_none() {
                    self.target_team_id = Some(
                        cat.career_team
                            .as_ref()
                            .map(|(tid, _)| *tid)
                            .unwrap_or(FREE_AGENTS_TEAM_ID),
                    );
                }
                self.catalog = Some(cat);
                self.run_catalog_search();
                self.push_log(format!("已从游戏内存加载 {cnt} 名球员 (共 {tbls} 张 TDB 表)"));
                if self.pending_auto_reapply && self.saved_edits.auto_reapply && !self.saved_edits.players.is_empty() {
                    self.reapply_all_saved(false);
                }
                true
            }
            Err(e) => {
                self.push_log(format!("❌ 加载内存数据库失败: {e}"));
                false
            }
        }
    }

    fn persist_saved_edits(&mut self) {
        if let Err(e) = self.saved_edits.save_to_disk() {
            self.push_log(format!("⚠️ 保存本地修改记录失败: {e}"));
        }
    }

    fn refresh_editor_fields_from_idx(&mut self, cat_idx: usize) {
        let Some(ref cat) = self.catalog else { return };
        let Some(pl) = cat.players.get(cat_idx).cloned() else { return };
        self.player_id_str = pl.player_id.to_string();
        self.selected_player_label = format!(
            "{} ({} | OVR {} / POT {} | {}★花式/{}★逆足 | Form {}/5 | 角色 {}+/{}++)",
            pl.name,
            pl.team_name,
            pl.overall,
            pl.potential,
            pl.skill_moves + 1,
            pl.weak_foot,
            pl.form,
            pl.role_plus_count(),
            pl.role_plusplus_count(),
        )
        .into();
        self.sel_styles = pl.playstyle_bits().into_iter().collect();
        self.sel_styles_plus = pl.playstyle_plus_bits().into_iter().collect();
        for &b in &self.sel_styles_plus {
            self.sel_styles.remove(&b);
        }
        self.positions = pl.positions.clone();
        self.form_val = pl.form.clamp(0, 5);
        self.append_positions = false;
    }

    /// 写入单个球员到游戏内存 TDB，并自动在 fc27_player_edits.toml 留存原厂快照 + 最新修改
    fn write_and_persist_player(&mut self, pid: u32, patch: &DirectPlayerWrite) {
        if !self.ensure_catalog_loaded() {
            return;
        }
        let need_orig = !self.saved_edits.contains(pid);
        let orig_snap = if need_orig {
            self.catalog
                .as_ref()
                .and_then(|cat| self.trainer.capture_tdb_snapshot(cat, pid).ok())
                .map(|(_, _, snap)| snap)
        } else {
            None
        };

        let write_res = match self.catalog.as_mut() {
            Some(cat) => self.trainer.write_tdb_player(cat, pid, patch),
            None => Err(anyhow::anyhow!("内存数据库未就绪")),
        };

        match write_res {
            Ok(msg) => {
                let mut saved_note = "";
                let captured = self
                    .catalog
                    .as_ref()
                    .and_then(|cat| self.trainer.capture_tdb_snapshot(cat, pid).ok());
                let cur_idx = if pid == self.player_id() {
                    self.catalog
                        .as_ref()
                        .and_then(|cat| cat.players.iter().position(|p| p.player_id == pid))
                } else {
                    None
                };
                if let Some((name, team, mod_snap)) = captured {
                    self.saved_edits.upsert(pid, name, team, orig_snap, mod_snap);
                    self.persist_saved_edits();
                    saved_note = " [已存本地快照，重启可自动保留且随时可还原原厂]";
                }
                if let Some(idx) = cur_idx {
                    self.refresh_editor_fields_from_idx(idx);
                }
                self.push_log(format!("{msg}{saved_note}"));
            }
            Err(e) => self.push_log(format!("❌ {e}")),
        }
    }

    /// 将 fc27_player_edits.toml 中保存的修改重新应用到当前游戏内存 TDB
    fn reapply_all_saved(&mut self, silent_if_not_ready: bool) {
        if self.saved_edits.players.is_empty() {
            if !silent_if_not_ready {
                self.push_log("本地暂无已保存的球员修改记录");
            }
            self.pending_auto_reapply = false;
            return;
        }
        if self.catalog.is_none() {
            match self.trainer.load_player_catalog() {
                Ok(cat) => {
                    self.catalog = Some(cat);
                }
                Err(e) => {
                    if !silent_if_not_ready {
                        self.push_log(format!("❌ 无法加载内存数据库以重应用修改: {e}"));
                    }
                    return;
                }
            }
        }
        let entries = self.saved_edits.players.clone();
        let total = entries.len();
        let mut applied = 0usize;
        let mut cur_idx_to_refresh = None;
        let cur_pid = self.player_id();
        if let Some(cat) = self.catalog.as_mut() {
            for entry in &entries {
                if let Ok(idx) = self.trainer.apply_tdb_snapshot(cat, entry.player_id, &entry.modified) {
                    applied += 1;
                    if entry.player_id == cur_pid {
                        cur_idx_to_refresh = Some(idx);
                    }
                }
            }
        }
        self.pending_auto_reapply = false;
        self.run_catalog_search();
        if let Some(idx) = cur_idx_to_refresh {
            self.refresh_editor_fields_from_idx(idx);
        }
        self.push_log(format!(
            "🔄 已重应用 {applied}/{total} 名已保存球员的修改 (随时可一键还原原厂数据)"
        ));
    }

    /// 恢复单个球员为首次修改前的原厂数据 (跨重启有效)
    fn restore_single_player(&mut self, pid: u32) {
        if pid == 0 {
            self.push_log("❌ 请先选择球员");
            return;
        }
        if !self.ensure_catalog_loaded() {
            return;
        }
        if let Some(entry) = self.saved_edits.find(pid).cloned() {
            let res = match self.catalog.as_mut() {
                Some(cat) => {
                    let r = self.trainer.apply_tdb_snapshot(cat, pid, &entry.original);
                    if r.is_ok() {
                        cat.forget_session_backup(pid);
                    }
                    r
                }
                None => Err(anyhow::anyhow!("内存数据库未就绪")),
            };
            match res {
                Ok(idx) => {
                    self.saved_edits.remove(pid);
                    self.persist_saved_edits();
                    self.run_catalog_search();
                    self.refresh_editor_fields_from_idx(idx);
                    self.push_log(format!(
                        "↩ 已将 {} (ID {pid}) 恢复为首次修改前的原厂数据(含34项能力/风格/位置)，并已清除本地持久记录",
                        entry.name
                    ));
                }
                Err(e) => self.push_log(format!("❌ 恢复失败: {e}")),
            }
            return;
        }
        let res = match self.catalog.as_mut() {
            Some(cat) => self.trainer.restore_tdb_player(cat, pid),
            None => Err(anyhow::anyhow!("内存数据库未就绪")),
        };
        match res {
            Ok((idx, msg)) => {
                self.run_catalog_search();
                self.refresh_editor_fields_from_idx(idx);
                self.push_log(msg);
            }
            Err(e) => self.push_log(format!("❌ {e}")),
        }
    }

    /// 一键将全部已保存修改的球员恢复为原厂默认数据
    fn restore_all_saved_players(&mut self) {
        if self.saved_edits.players.is_empty() {
            self.push_log("当前没有已保存的球员修改记录");
            return;
        }
        if !self.ensure_catalog_loaded() {
            return;
        }
        let entries = self.saved_edits.players.clone();
        let cur_pid = self.player_id();
        let mut restored = 0usize;
        let mut remaining = Vec::new();
        let mut cur_idx_to_refresh = None;
        if let Some(cat) = self.catalog.as_mut() {
            for entry in entries {
                match self.trainer.apply_tdb_snapshot(cat, entry.player_id, &entry.original) {
                    Ok(idx) => {
                        cat.forget_session_backup(entry.player_id);
                        restored += 1;
                        if entry.player_id == cur_pid {
                            cur_idx_to_refresh = Some(idx);
                        }
                    }
                    Err(_) => remaining.push(entry),
                }
            }
        }
        self.saved_edits.players = remaining;
        self.pending_auto_reapply = false;
        self.persist_saved_edits();
        self.run_catalog_search();
        if let Some(idx) = cur_idx_to_refresh {
            self.refresh_editor_fields_from_idx(idx);
        }
        self.push_log(format!("↩ 已将 {restored} 名球员全部恢复为原厂默认数据"));
    }

    fn select_saved_player(&mut self, pid: u32) {
        if !self.ensure_catalog_loaded() {
            return;
        }
        if let Some(idx) = self
            .catalog
            .as_ref()
            .and_then(|c| c.players.iter().position(|p| p.player_id == pid))
        {
            self.load_player_into_editor(idx);
        } else {
            self.player_id_str = pid.to_string();
            self.push_log(format!("⚠️ 当前内存球员库中未找到 ID={pid}"));
        }
    }

    fn execute_batch_transfer(&mut self) {
        if self.transfer_selected.is_empty() {
            self.push_log("❌ 请先在下方球员列表中勾选至少一名球员");
            return;
        }
        let Some(target_tid) = self.target_team_id else {
            self.push_log("❌ 请先选择目标球队");
            return;
        };
        if !self.ensure_catalog_loaded() {
            return;
        }
        let pids: Vec<u32> = self.transfer_selected.iter().copied().collect();
        let cur_pid = self.player_id();
        let res = match self.catalog.as_mut() {
            Some(cat) => self.trainer.batch_transfer_tdb_players(cat, &pids, target_tid),
            None => Err(anyhow::anyhow!("内存数据库未就绪")),
        };
        match res {
            Ok(msg) => {
                self.transfer_selected.clear();
                self.run_catalog_search();
                if let Some(idx) = self
                    .catalog
                    .as_ref()
                    .and_then(|c| c.players.iter().position(|p| p.player_id == cur_pid))
                {
                    self.refresh_editor_fields_from_idx(idx);
                }
                self.push_log(msg);
            }
            Err(e) => self.push_log(format!("❌ 批量转会失败: {e}")),
        }
    }

    fn undo_batch_transfer(&mut self) {
        if !self.ensure_catalog_loaded() {
            return;
        }
        let cur_pid = self.player_id();
        let res = match self.catalog.as_mut() {
            Some(cat) => self.trainer.undo_last_tdb_transfer(cat),
            None => Err(anyhow::anyhow!("内存数据库未就绪")),
        };
        match res {
            Ok(msg) => {
                self.run_catalog_search();
                if let Some(idx) = self
                    .catalog
                    .as_ref()
                    .and_then(|c| c.players.iter().position(|p| p.player_id == cur_pid))
                {
                    self.refresh_editor_fields_from_idx(idx);
                }
                self.push_log(msg);
            }
            Err(e) => self.push_log(format!("❌ 撤销批量转会失败: {e}")),
        }
    }

    fn run_catalog_search(&mut self) {
        let Some(ref cat) = self.catalog else {
            self.search_results.clear();
            return;
        };
        let career_tid = if self.only_career_team {
            cat.career_team.as_ref().map(|(tid, _)| *tid)
        } else {
            None
        };
        let terms: Vec<String> = self
            .search_query
            .split_whitespace()
            .map(|s| s.to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let mut out = Vec::with_capacity(80);
        for (i, pl) in cat.players.iter().enumerate() {
            if let Some(tid) = career_tid {
                if pl.team_id != tid {
                    continue;
                }
            }
            if self.only_free_agents && pl.team_id != FREE_AGENTS_TEAM_ID && pl.team_id != 0 {
                continue;
            }
            if !self.filter_positions.is_empty() {
                let pos_match = match self.pos_filter_mode {
                    PositionFilterMode::All => pl
                        .positions
                        .iter()
                        .any(|&p| self.filter_positions.contains(&normalize_filter_pos(p))),
                    PositionFilterMode::Main => pl
                        .positions
                        .first()
                        .is_some_and(|&p| self.filter_positions.contains(&normalize_filter_pos(p))),
                    PositionFilterMode::Alternate => pl
                        .positions
                        .iter()
                        .skip(1)
                        .any(|&p| self.filter_positions.contains(&normalize_filter_pos(p))),
                };
                if !pos_match {
                    continue;
                }
            }
            if terms.is_empty() || terms.iter().all(|t| pl.search_key.contains(t)) {
                out.push(i);
                if out.len() >= 80 {
                    break;
                }
            }
        }
        self.search_results = out;
    }

    fn load_player_into_editor(&mut self, cat_idx: usize) {
        let Some((name, pid)) = self
            .catalog
            .as_ref()
            .and_then(|c| c.players.get(cat_idx))
            .map(|pl| (pl.name.clone(), pl.player_id))
        else {
            return;
        };
        self.refresh_editor_fields_from_idx(cat_idx);
        self.tab = Tab::Player;
        self.push_log(format!("已载入内存球员 {name} (ID {pid}) 到编辑器"));
    }

    fn build_direct_write(&self) -> DirectPlayerWrite {
        DirectPlayerWrite {
            overall: self.perm_ovr99.then_some(99),
            potential: self.perm_pot99.then_some(99),
            all_attrs_99: self.perm_all99,
            skill_moves: self.perm_5star.then_some(4),
            weak_foot: self.perm_5star.then_some(5),
            form: self.apply_form.then_some(self.form_val),
            heal_and_clear_cards: self.heal_clear_cards,
            add_birthdate_days: self.perm_rejuv.then_some(5 * 365),
            positions: (!self.positions.is_empty()).then(|| (self.positions.clone(), self.append_positions)),
            upgrade_roles_plusplus: self.perm_roles_plusplus,
            playstyles: (!self.sel_styles.is_empty() || self.replace_playstyles_mem)
                .then(|| self.sel_styles.iter().copied().collect()),
            playstyles_plus: (!self.sel_styles_plus.is_empty() || self.replace_playstyles_mem)
                .then(|| self.sel_styles_plus.iter().copied().collect()),
            replace_playstyles: self.replace_playstyles_mem,
        }
    }

    fn push_log(&mut self, s: impl Into<SharedString>) {
        self.log.push(s.into());
        if self.log.len() > 25 {
            self.log.remove(0);
        }
    }

    fn report(&mut self, r: anyhow::Result<impl Into<SharedString>>) {
        match r {
            Ok(m) => self.push_log(m),
            Err(e) => self.push_log(format!("❌ {e}")),
        }
    }

    /// 根据当前识别模式与人类操控队列，解析 `(our_side, opp_side, our_tag, opp_tag)` (0=主队, 1=客队)
    fn our_and_opp_sides(&self) -> (u32, u32, &'static str, &'static str) {
        let our = match self.trainer.team_mode().as_str() {
            "home" => 0,
            "away" => 1,
            _ => {
                if self.human_teams.as_slice() == [1] {
                    1
                } else {
                    0
                }
            }
        };
        if our == 1 {
            (1, 0, "我方(客)", "对手(主)")
        } else {
            (0, 1, "我方(主)", "对手(客)")
        }
    }

    fn refresh_match_status(&mut self) {
        if !self.trainer.is_attached() {
            self.match_status = "未连接".into();
            self.human_teams.clear();
            self.cpu_difficulty = -1;
        } else {
            self.trainer.sync_match_rules();
            self.cpu_difficulty = self.trainer.read_cpu_difficulty().unwrap_or(-1);
            if let Some(info) = self.trainer.read_match_info() {
                self.human_teams = info.human_teams.clone();
                self.match_status = info.format_summary().into();
            } else {
                self.human_teams.clear();
                self.match_status = "已连接 (等待进入比赛)".into();
            }
        }
    }
}

// ---------------- UI 小部件 ----------------
fn button(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool) -> Stateful<Div> {
    let (bg, fg) = if active { (ACCENT, 0x0b0d10) } else { (BTN, TEXT) };
    div()
        .id(id.into())
        .px_3()
        .py_1()
        .rounded_md()
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .text_sm()
        .cursor_pointer()
        .hover(move |s| if active { s } else { s.bg(rgb(BTN_HOVER)) })
        .child(label.into())
}

fn danger_button(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool) -> Stateful<Div> {
    let (bg, fg) = if active { (DANGER, 0xffffff) } else { (BTN, TEXT) };
    div()
        .id(id.into())
        .px_3()
        .py_1()
        .rounded_md()
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .text_sm()
        .cursor_pointer()
        .hover(move |s| if active { s } else { s.bg(rgb(BTN_HOVER)) })
        .child(label.into())
}

fn input_box(id: impl Into<ElementId>, label: &str, value: &str, focused: bool) -> Stateful<Div> {
    div()
        .id(id.into())
        .min_w(px(160.))
        .px_3()
        .py_1()
        .rounded_md()
        .bg(rgb(BG))
        .border_1()
        .border_color(rgb(if focused { ACCENT } else { 0x3b4359 }))
        .text_sm()
        .text_color(rgb(TEXT))
        .cursor_pointer()
        .child(format!("{label}: {value}{}", if focused { "▏" } else { "" }))
}

fn pos_radio(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(BTN)))
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .rounded_full()
                .border_2()
                .border_color(rgb(ACCENT))
                .bg(rgb(if active { ACCENT } else { BG })),
        )
        .child(
            div()
                .text_sm()
                .text_color(rgb(if active { TEXT } else { DIM }))
                .child(label.into()),
        )
}

fn pos_checkbox(id: impl Into<ElementId>, label: impl Into<SharedString>, checked: bool) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(BTN)))
        .child(
            div()
                .w(px(15.))
                .h(px(15.))
                .rounded_sm()
                .border_2()
                .border_color(rgb(ACCENT))
                .bg(rgb(if checked { ACCENT } else { BG }))
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(rgb(0x0b0d10))
                .child(if checked { "✓" } else { "" }),
        )
        .child(
            div()
                .text_sm()
                .text_color(rgb(if checked { ACCENT } else { TEXT }))
                .child(label.into()),
        )
}

fn panel(title: &str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded_lg()
        .bg(rgb(PANEL))
        .child(div().text_color(rgb(GOLD)).font_weight(gpui::FontWeight::BOLD).child(title.to_string()))
}

fn row() -> Div {
    div().flex().flex_row().flex_wrap().items_center().gap_2()
}

impl TrainerApp {
    fn render_match_tab(&self, cx: &mut Context<Self>) -> Div {
        let frozen = self.trainer.timer_frozen();
        let stamina = self.trainer.infinite_stamina();
        let opp_drain = self.trainer.opp_zero_stamina();
        let no_rules = self.trainer.no_rules_enabled();
        let unlim_subs = self.trainer.unlimited_subs();
        let bench_9 = self.trainer.bench_9_enabled;
        let team99 = self.trainer.our_team_99();
        let star5 = self.trainer.our_team_5star_skills();
        let cur_team_mode = self.trainer.team_mode();

        // 1. 比赛时钟面板
        let mut speed_row = row().child(div().text_sm().text_color(rgb(DIM)).child("时间流速："));
        for (i, mult) in [0.25f32, 0.5, 1.0, 2.0, 4.0].into_iter().enumerate() {
            speed_row = speed_row.child(
                button(ElementId::NamedInteger("spd".into(), i as u64), format!("{mult}x"), false).on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        let r = this.trainer.set_clock_speed(mult);
                        this.report(r);
                        this.refresh_match_status();
                        cx.notify();
                    }),
                ),
            );
        }

        let mut jump_row = row()
            .child(
                input_box("inp_min", "跳转分钟", &self.jump_min_str, self.active_input == ActiveInput::JumpMin)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.active_input = ActiveInput::JumpMin;
                        window.focus(&this.focus, cx);
                        cx.notify();
                    })),
            )
            .child(button("do_jump", "立即跳转", true).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                let m = this.jump_min_str.parse::<u32>().unwrap_or(0);
                let r = this.trainer.jump_to_minute(m);
                this.report(r);
                this.refresh_match_status();
                cx.notify();
            })));
        for (i, preset) in [10u32, 44, 60, 89, 119].into_iter().enumerate() {
            jump_row = jump_row.child(
                button(ElementId::NamedInteger("jmp".into(), i as u64), format!("{preset}'"), false).on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.jump_min_str = preset.to_string();
                        let r = this.trainer.jump_to_minute(preset);
                        this.report(r);
                        this.refresh_match_status();
                        cx.notify();
                    }),
                ),
            );
        }

        let clock_panel = panel("⏱ 比赛时间控制")
            .child(
                row()
                    .child(
                        button(
                            "timer",
                            if frozen { "▶ 解除冻结比赛时间 [F1]" } else { "⏸ 冻结比赛时间 [F1]" },
                            frozen,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_timer_frozen(!frozen).map(|_| {
                                if frozen { "比赛时间已解冻" } else { "比赛时间已冻结" }
                            });
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        button("unfreeze_force", "🔓 强制解冻时间", false).on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                let r = this.trainer.set_timer_frozen(false).map(|_| "已强制解除比赛时间冻结");
                                this.report(r);
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        danger_button("end_half", "⏭ 一键结束当前半场 [F4]", false).on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                let r = this.trainer.trigger_half_end();
                                this.report(r);
                                this.refresh_match_status();
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        danger_button("reset_all_match", "🔄 一键恢复本场全部默认", false).on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                let r = this.trainer.reset_all_match_mods();
                                this.report(r);
                                this.refresh_match_status();
                                cx.notify();
                            },
                        )),
                    ),
            )
            .child(speed_row)
            .child(jump_row);

        // 2. 体力控制面板
        let mut team_row = row().child(div().text_sm().text_color(rgb(DIM)).child("我方识别模式："));
        for (mode, label) in [("auto", "自动识别人类"), ("home", "主队"), ("away", "客队"), ("both", "双方")] {
            team_row = team_row.child(
                button(SharedString::from(format!("tm_{mode}")), label, cur_team_mode == mode).on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.trainer.set_team_mode(mode);
                        this.refresh_match_status();
                        cx.notify();
                    }),
                ),
            );
        }
        let mut fmul_row = row().child(div().text_sm().text_color(rgb(DIM)).child("全局疲劳消耗倍率："));
        for (i, (m, lbl)) in [(0.0f32, "0x 无消耗"), (0.25, "0.25x"), (1.0, "1.0x 默认"), (3.0, "3.0x 极速耗尽")]
            .into_iter()
            .enumerate()
        {
            fmul_row = fmul_row.child(
                button(ElementId::NamedInteger("fmul".into(), i as u64), lbl, false).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        let r = this.trainer.set_fatigue_multiplier(m);
                        this.report(r);
                        cx.notify();
                    },
                )),
            );
        }

        let stamina_panel = panel("⚡ 体力与疲劳控制")
            .child(
                row()
                    .child(
                        button(
                            "stamina",
                            if stamina { "⚡ 我方无限体力：开启 [F2]" } else { "⚡ 我方无限体力 [F2]" },
                            stamina,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_infinite_stamina(!stamina).map(|_| {
                                if stamina { "无限体力已关闭" } else { "我方无限体力已开启" }
                            });
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        danger_button(
                            "opp_drain",
                            if opp_drain { "💀 对手全员零体力：开启 [F3]" } else { "💀 对手全员零体力 [F3]" },
                            opp_drain,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_opp_zero_stamina(!opp_drain).map(|_| {
                                if opp_drain { "对手零体力已关闭" } else { "对手全员零体力已开启" }
                            });
                            this.report(r);
                            cx.notify();
                        })),
                    ),
            )
            .child(team_row)
            .child(fmul_row);

        // 3. 比分 & 裁判 & 局内球员强化面板
        let (our_side, opp_side, our_lbl, opp_lbl) = self.our_and_opp_sides();
        let score_row = row()
            .child(div().text_sm().text_color(rgb(DIM)).child("实时比分修改："))
            .child(
                button("our_plus", format!("{our_lbl} +1 球"), false).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        let r = this.trainer.adjust_score(our_side, 1);
                        this.report(r);
                        this.refresh_match_status();
                        cx.notify();
                    },
                )),
            )
            .child(
                button("our_minus", format!("{our_lbl} -1 球"), false).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        let r = this.trainer.adjust_score(our_side, -1);
                        this.report(r);
                        this.refresh_match_status();
                        cx.notify();
                    },
                )),
            )
            .child(
                button("opp_plus", format!("{opp_lbl} +1 球"), false).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        let r = this.trainer.adjust_score(opp_side, 1);
                        this.report(r);
                        this.refresh_match_status();
                        cx.notify();
                    },
                )),
            )
            .child(
                button("opp_minus", format!("{opp_lbl} -1 球"), false).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        let r = this.trainer.adjust_score(opp_side, -1);
                        this.report(r);
                        this.refresh_match_status();
                        cx.notify();
                    },
                )),
            );

        let mut delta_row = row().child(div().text_sm().text_color(rgb(DIM)).child("全员局内属性增量："));
        for (i, d) in [-20.0f32, 0.0, 15.0, 30.0].into_iter().enumerate() {
            delta_row = delta_row.child(
                button(ElementId::NamedInteger("hrd".into(), i as u64), format!("{d:+.0}"), false).on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        let r = this.trainer.set_house_rules_attr_delta(d);
                        this.report(r);
                        cx.notify();
                    }),
                ),
            );
        }

        let boost_panel = panel("🔥 比分 / 裁判规则 / 局内强化")
            .child(score_row)
            .child(
                row()
                    .child(
                        button(
                            "norules",
                            if no_rules { "🚫 无犯规/无越位/无伤病：开启 [F6]" } else { "🚫 无犯规/无越位/无伤病 [F6]" },
                            no_rules,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_no_rules(!no_rules);
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "unlim_subs",
                            if unlim_subs { "🔁 无限换人(不限人数/窗口)：开启" } else { "🔁 无限换人(不限人数/窗口)" },
                            unlim_subs,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_unlimited_subs(!unlim_subs);
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "bench_9",
                            if bench_9 { "🪑 替补席扩充至 9 人：开启" } else { "🪑 替补席扩充至 9 人(赛前生效)" },
                            bench_9,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_bench_9(!bench_9);
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "team99",
                            if team99 { "👑 我方全员 99 全属性：开启 [F5]" } else { "👑 我方全员 99 全属性 [F5]" },
                            team99,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_our_team_99(!team99);
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "star5",
                            if star5 { "⭐ 我方全员 5★ 花式：开启" } else { "⭐ 我方全员 5★ 花式" },
                            star5,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_our_team_5star_skills(!star5);
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        button("inject_ps_all", "🌟 局内全队一键全金标 PlayStyle+", false).on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                let all_plus: Vec<u32> = this.styles.iter().map(|s| s.bit).collect();
                                let r = this.trainer.apply_playstyles_in_match(&[], &all_plus);
                                this.report(r);
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        button(
                            "inject_ps",
                            format!(
                                "✨ 局内注入已选风格给全队 (已选 {}普/{}金)",
                                self.sel_styles.len(),
                                self.sel_styles_plus.len()
                            ),
                            false,
                        )
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            let n: Vec<u32> = this.sel_styles.iter().copied().collect();
                            let p: Vec<u32> = this.sel_styles_plus.iter().copied().collect();
                            let r = this.trainer.apply_playstyles_in_match(&n, &p);
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "restore_ps",
                            if self.trainer.playstyles_modified() {
                                "↩ 恢复全队默认风格"
                            } else {
                                "↩ 恢复默认风格"
                            },
                            self.trainer.playstyles_modified(),
                        )
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.restore_playstyles_in_match();
                            this.report(r);
                            cx.notify();
                        })),
                    ),
            )
            .child(delta_row);

        // 4. 进阶玩法 & 娱乐恶搞面板
        let no_err = self.trainer.no_kick_error;
        let mad_dog = self.trainer.mad_dog_press_enabled;
        let shot_side = self.trainer.force_shot_side;
        let no_gk_rush = self.trainer.no_cpu_gk_rush;
        let pen_line = self.trainer.penalty_overlay;
        let dis_h = self.trainer.disable_home_goal;
        let dis_a = self.trainer.disable_away_goal;
        let gg_h = self.trainer.golden_home;
        let gg_a = self.trainer.golden_away;
        let gv_h = self.trainer.home_goal_val;
        let gv_a = self.trainer.away_goal_val;

        let fun_row1 = row()
            .child(
                button(
                    "mad_dog",
                    if mad_dog {
                        "🐕 疯狗逼抢(免按十字键常驻全队逼抢+全速协防+AI自动抢)：开启"
                    } else {
                        "🐕 疯狗逼抢(免按十字键常驻全队逼抢+全速协防+AI自动抢)"
                    },
                    mad_dog,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let r = this.trainer.set_mad_dog_press(!mad_dog);
                    this.report(r);
                    cx.notify();
                })),
            )
            .child(
                button(
                    "no_kerr",
                    if no_err { "🎯 百发百中(无射传误差)：开启" } else { "🎯 百发百中(无射传误差)" },
                    no_err,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let r = this.trainer.set_disable_kick_error(!no_err);
                    this.report(r);
                    cx.notify();
                })),
            )
            .child(
                button(
                    "no_gkrush",
                    if no_gk_rush { "🧤 禁止CPU门将出击：开启" } else { "🧤 禁止CPU门将出击" },
                    no_gk_rush,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let r = this.trainer.set_disable_cpu_gk_rush(!no_gk_rush);
                    this.report(r);
                    cx.notify();
                })),
            )
            .child(
                button(
                    "pen_ov",
                    if pen_line { "📐 点球常驻辅助线：开启" } else { "📐 点球常驻辅助线" },
                    pen_line,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let r = this.trainer.set_penalty_overlay(!pen_line);
                    this.report(r);
                    cx.notify();
                })),
            );

        let shot_side_row = row()
            .child(div().text_sm().text_color(rgb(DIM)).child("强制射门锁死角："))
            .child(button("ss_0", "关闭", shot_side == -2).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                let r = this.trainer.set_force_shot_side(-2);
                this.report(r);
                cx.notify();
            })))
            .child(button("ss_1", "⬅ 锁左死角", shot_side == 1).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                let r = this.trainer.set_force_shot_side(1);
                this.report(r);
                cx.notify();
            })))
            .child(button("ss_2", "➡ 锁右死角", shot_side == 2).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                let r = this.trainer.set_force_shot_side(2);
                this.report(r);
                cx.notify();
            })));

        let our_banned = if our_side == 0 { dis_h } else { dis_a };
        let opp_banned = if opp_side == 0 { dis_h } else { dis_a };
        let our_gg = if our_side == 0 { gg_h } else { gg_a };
        let opp_gg = if opp_side == 0 { gg_h } else { gg_a };
        let our_gv = if our_side == 0 { gv_h } else { gv_a };
        let opp_gv = if opp_side == 0 { gv_h } else { gv_a };

        let goal_rules_row = row()
            .child(div().text_sm().text_color(rgb(DIM)).child("进球与金球规则："))
            .child(
                button(
                    "dg_opp",
                    if opp_banned {
                        format!("🛡️ 禁{opp_lbl}进球(封我门)：开")
                    } else {
                        format!("🛡️ 禁{opp_lbl}进球(封我门)")
                    },
                    opp_banned,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let (nh, na) = if opp_side == 0 { (!dis_h, dis_a) } else { (dis_h, !dis_a) };
                    let r = this.trainer.set_disabled_goals(nh, na);
                    this.report(r);
                    this.refresh_match_status();
                    cx.notify();
                })),
            )
            .child(
                danger_button(
                    "dg_our",
                    if our_banned {
                        format!("🧱 禁{our_lbl}进球(封对手门)：开")
                    } else {
                        format!("🧱 禁{our_lbl}进球(封对手门)")
                    },
                    our_banned,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let (nh, na) = if our_side == 0 { (!dis_h, dis_a) } else { (dis_h, !dis_a) };
                    let r = this.trainer.set_disabled_goals(nh, na);
                    this.report(r);
                    this.refresh_match_status();
                    cx.notify();
                })),
            )
            .child(
                button(
                    "gg_our",
                    if our_gg {
                        format!("🥇 {our_lbl}金球制胜：开")
                    } else {
                        format!("🥇 {our_lbl}金球制胜")
                    },
                    our_gg,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let (nh, na) = if our_side == 0 { (!gg_h, gg_a) } else { (gg_h, !gg_a) };
                    let r = this.trainer.set_golden_goal(nh, na);
                    this.report(r);
                    cx.notify();
                })),
            )
            .child(
                button(
                    "gg_opp",
                    if opp_gg {
                        format!("🥇 {opp_lbl}金球制胜：开")
                    } else {
                        format!("🥇 {opp_lbl}金球制胜")
                    },
                    opp_gg,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let (nh, na) = if opp_side == 0 { (!gg_h, gg_a) } else { (gg_h, !gg_a) };
                    let r = this.trainer.set_golden_goal(nh, na);
                    this.report(r);
                    cx.notify();
                })),
            );

        let mut gval_row = row().child(
            div()
                .text_sm()
                .text_color(rgb(DIM))
                .child(format!("进球倍数 (一球顶N球)：{our_lbl}")),
        );
        for (i, v) in [1i32, 2, 3, 5, 10].into_iter().enumerate() {
            gval_row = gval_row.child(
                button(ElementId::NamedInteger("gv_our".into(), i as u64), format!("{v}x"), our_gv == v).on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        let (nh, na) = if our_side == 0 {
                            (v, this.trainer.away_goal_val)
                        } else {
                            (this.trainer.home_goal_val, v)
                        };
                        let r = this.trainer.set_goal_value(nh, na);
                        this.report(r);
                        cx.notify();
                    }),
                ),
            );
        }
        gval_row = gval_row.child(div().text_sm().text_color(rgb(DIM)).child(format!(" | {opp_lbl}")));
        for (i, v) in [1i32, 2, 3, 5, 10].into_iter().enumerate() {
            gval_row = gval_row.child(
                button(ElementId::NamedInteger("gv_opp".into(), i as u64), format!("{v}x"), opp_gv == v).on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        let (nh, na) = if opp_side == 0 {
                            (v, this.trainer.away_goal_val)
                        } else {
                            (this.trainer.home_goal_val, v)
                        };
                        let r = this.trainer.set_goal_value(nh, na);
                        this.report(r);
                        cx.notify();
                    }),
                ),
            );
        }

        let cur_diff = self.cpu_difficulty;
        let mut diff_row = row().child(div().text_sm().text_color(rgb(DIM)).child("局内实时 CPU 难度："));
        for &(lvl, name, _) in DIFFICULTY_LEVELS {
            diff_row = diff_row.child(
                button(ElementId::NamedInteger("dif".into(), lvl as u64), name, cur_diff == lvl).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        let r = this.trainer.set_cpu_difficulty(lvl);
                        this.report(r);
                        this.refresh_match_status();
                        cx.notify();
                    },
                )),
            );
        }

        let fun_panel = panel("🎮 进阶玩法 & 娱乐恶搞 (射门/球门/金球/多倍得分/实时难度)")
            .child(fun_row1)
            .child(shot_side_row)
            .child(goal_rules_row)
            .child(gval_row)
            .child(diff_row);

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(clock_panel)
            .child(stamina_panel)
            .child(boost_panel)
            .child(fun_panel)
    }

    fn render_browser_tab(&self, cx: &mut Context<Self>) -> Div {
        let stats = match &self.catalog {
            Some(cat) => {
                let cm = match &cat.career_team {
                    Some((tid, name)) => format!(" | 当前生涯球队: {name} (ID {tid})"),
                    None => String::new(),
                };
                format!(
                    "已加载 {} 名球员 (共 {} 张 TDB 表){} | 当前匹配 {} 条",
                    cat.players.len(),
                    cat.total_tables,
                    cm,
                    self.search_results.len()
                )
            }
            None => "尚未加载内存球员库 — 连接 FC27.exe 后点击下方按钮加载 (约 0.3 秒)".into(),
        };

        let top_row = row()
            .child(button("load_tdb", "🔄 从 FC27.exe 内存加载/刷新球员库", true).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.catalog = None;
                    this.ensure_catalog_loaded();
                    cx.notify();
                },
            )))
            .child(
                input_box(
                    "inp_search",
                    "搜索姓名/球队/ID",
                    if self.search_query.is_empty() { "(点击输入)" } else { &self.search_query },
                    self.active_input == ActiveInput::PlayerSearch,
                )
                .min_w(px(260.))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.active_input = ActiveInput::PlayerSearch;
                    window.focus(&this.focus, cx);
                    cx.notify();
                })),
            )
            .child(
                button("flt_cm", "⭐ 只看我方生涯球队", self.only_career_team).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.only_career_team = !this.only_career_team;
                        if this.only_career_team {
                            this.only_free_agents = false;
                        }
                        this.run_catalog_search();
                        cx.notify();
                    },
                )),
            )
            .child(
                button("flt_fa", "🆓 只看自由球员", self.only_free_agents).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.only_free_agents = !this.only_free_agents;
                        if this.only_free_agents {
                            this.only_career_team = false;
                        }
                        this.run_catalog_search();
                        cx.notify();
                    },
                )),
            )
            .child(button("clr_srch", "清空", false).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.search_query.clear();
                this.only_career_team = false;
                this.only_free_agents = false;
                this.filter_positions.clear();
                this.pos_filter_mode = PositionFilterMode::All;
                this.run_catalog_search();
                cx.notify();
            })));

        // 按位置筛选面板 (All / Main / Alternate + 后防 / 中场 / 锋线)
        let mut pos_mode_row = row()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(TEXT))
                    .child("POSITIONS 位置筛选："),
            )
            .child(
                pos_radio("pf_all", "All (全部)", self.pos_filter_mode == PositionFilterMode::All).on_click(
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.pos_filter_mode = PositionFilterMode::All;
                        this.run_catalog_search();
                        cx.notify();
                    }),
                ),
            )
            .child(
                pos_radio("pf_main", "Main (主位置)", self.pos_filter_mode == PositionFilterMode::Main).on_click(
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.pos_filter_mode = PositionFilterMode::Main;
                        this.run_catalog_search();
                        cx.notify();
                    }),
                ),
            )
            .child(
                pos_radio(
                    "pf_alt",
                    "Alternate (副位置)",
                    self.pos_filter_mode == PositionFilterMode::Alternate,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.pos_filter_mode = PositionFilterMode::Alternate;
                    this.run_catalog_search();
                    cx.notify();
                })),
            );
        if !self.filter_positions.is_empty() {
            pos_mode_row = pos_mode_row
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(ACCENT))
                        .child(format!("已选 {} 个位置", self.filter_positions.len())),
                )
                .child(button("pf_clr", "清空位置", false).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.filter_positions.clear();
                        this.run_catalog_search();
                        cx.notify();
                    },
                )));
        } else {
            pos_mode_row = pos_mode_row.child(
                div()
                    .text_xs()
                    .text_color(rgb(DIM))
                    .child("(点击分组标题可一键全选/取消该组)"),
            );
        }

        let mut pos_groups_row = div().flex().flex_row().flex_wrap().gap_6();
        for &(grp_id, grp_label, items) in POS_FILTER_GROUPS {
            let all_checked = items.iter().all(|&(_, pid)| self.filter_positions.contains(&pid));
            let mut items_row = div().flex().flex_row().flex_wrap().gap_2();
            for &(pname, pid) in items {
                let checked = self.filter_positions.contains(&pid);
                items_row = items_row.child(
                    pos_checkbox(ElementId::NamedInteger("pfpos".into(), pid as u64), pname, checked).on_click(
                        cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if !this.filter_positions.remove(&pid) {
                                this.filter_positions.insert(pid);
                            }
                            this.run_catalog_search();
                            cx.notify();
                        }),
                    ),
                );
            }
            let grp_box = div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .id(grp_id)
                        .text_xs()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(rgb(if all_checked { ACCENT } else { DIM }))
                        .cursor_pointer()
                        .hover(|s| s.text_color(rgb(TEXT)))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if items.iter().all(|&(_, pid)| this.filter_positions.contains(&pid)) {
                                for &(_, pid) in items {
                                    this.filter_positions.remove(&pid);
                                }
                            } else {
                                for &(_, pid) in items {
                                    this.filter_positions.insert(pid);
                                }
                            }
                            this.run_catalog_search();
                            cx.notify();
                        }))
                        .child(grp_label),
                )
                .child(items_row);
            pos_groups_row = pos_groups_row.child(grp_box);
        }

        let pos_filter_card = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded_md()
            .bg(rgb(BG))
            .border_1()
            .border_color(rgb(0x2f374a))
            .child(pos_mode_row)
            .child(pos_groups_row);

        // 批量转会控制栏
        let selected_cnt = self.transfer_selected.len();
        let target_label = match (self.target_team_id, self.catalog.as_ref()) {
            (Some(tid), Some(cat)) => format!("{} (ID:{tid})", cat.team_display_name(tid)),
            (Some(FREE_AGENTS_TEAM_ID), None) => format!("自由球员 (ID:{FREE_AGENTS_TEAM_ID})"),
            (Some(tid), None) => format!("Team #{tid}"),
            (None, _) => "未选择目标球队".into(),
        };
        let career_tid = self.catalog.as_ref().and_then(|c| c.career_team.as_ref().map(|(id, _)| *id));
        let career_name = self
            .catalog
            .as_ref()
            .and_then(|c| c.career_team.as_ref().map(|(_, n)| n.clone()));
        let undo_info = self
            .catalog
            .as_ref()
            .and_then(|c| c.last_transfer_summary().map(|(n, name)| (n, name.to_string())));

        let mut xfer_action_row = row()
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(GOLD))
                    .child(format!("🚚 批量球员转会 (已选 {selected_cnt} 人)")),
            )
            .child(button("xfer_sel_all", "☑ 全选当前结果", false).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    if let Some(ref cat) = this.catalog {
                        for &idx in &this.search_results {
                            if let Some(pl) = cat.players.get(idx) {
                                this.transfer_selected.insert(pl.player_id);
                            }
                        }
                    }
                    cx.notify();
                },
            )))
            .child(button("xfer_clr_sel", "☐ 清空勾选", false).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.transfer_selected.clear();
                    cx.notify();
                },
            )))
            .child(
                button(
                    "xfer_exec",
                    format!("🚀 批量转会已选 {selected_cnt} 人 → {target_label}"),
                    selected_cnt > 0 && self.target_team_id.is_some(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.execute_batch_transfer();
                    cx.notify();
                })),
            )
            .child(button("xfer_reidx", "🔧 重建转会索引", false).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    if this.ensure_catalog_loaded() {
                        let r = match this.catalog.as_ref() {
                            Some(cat) => this.trainer.rebuild_tdb_transfer_indexes(cat),
                            None => Err(anyhow::anyhow!("内存数据库未就绪")),
                        };
                        this.report(r);
                    }
                    cx.notify();
                },
            )));
        if let Some((undo_n, undo_club)) = undo_info {
            xfer_action_row = xfer_action_row.child(
                button(
                    "xfer_undo",
                    format!("↩ 撤销上次转会 ({undo_n}人←{undo_club})"),
                    false,
                )
                .bg(rgb(DANGER))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.undo_batch_transfer();
                    cx.notify();
                })),
            );
        }

        let mut xfer_target_row = row().child(div().text_sm().text_color(rgb(DIM)).child("目标球队："));
        if let (Some(ctid), Some(cname)) = (career_tid, career_name) {
            xfer_target_row = xfer_target_row.child(
                button(
                    "xfer_tgt_cm",
                    format!("⭐ 我方生涯球队 ({cname})"),
                    self.target_team_id == Some(ctid),
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.target_team_id = Some(ctid);
                    cx.notify();
                })),
            );
        }
        xfer_target_row = xfer_target_row
            .child(
                button(
                    "xfer_tgt_fa",
                    "🆓 自由球员 (解约)",
                    self.target_team_id == Some(FREE_AGENTS_TEAM_ID),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.target_team_id = Some(FREE_AGENTS_TEAM_ID);
                    cx.notify();
                })),
            )
            .child(
                input_box(
                    "inp_team_search",
                    "搜任意俱乐部/ID",
                    if self.team_search_query.is_empty() {
                        "(输入队名或ID)"
                    } else {
                        &self.team_search_query
                    },
                    self.active_input == ActiveInput::TeamSearch,
                )
                .min_w(px(230.))
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.active_input = ActiveInput::TeamSearch;
                    window.focus(&this.focus, cx);
                    cx.notify();
                })),
            );

        let mut xfer_card = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded_md()
            .bg(rgb(BG))
            .border_1()
            .border_color(rgb(0x2f374a))
            .child(xfer_action_row)
            .child(xfer_target_row);

        if let Some(ref cat) = self.catalog {
            if !self.team_search_query.trim().is_empty() {
                let matches = cat.search_transfer_teams(&self.team_search_query, 10);
                let mut chips = row().child(div().text_xs().text_color(rgb(DIM)).child("点选目标俱乐部："));
                if matches.is_empty() {
                    chips = chips.child(div().text_xs().text_color(rgb(DIM)).child("无匹配俱乐部"));
                } else {
                    for t in matches {
                        let tid = t.team_id;
                        let active = self.target_team_id == Some(tid);
                        chips = chips.child(
                            button(
                                ElementId::NamedInteger("xtgt".into(), tid as u64),
                                format!("{} ({tid})", t.name),
                                active,
                            )
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.target_team_id = Some(tid);
                                cx.notify();
                            })),
                        );
                    }
                }
                xfer_card = xfer_card.child(chips);
            } else {
                xfer_card = xfer_card.child(div().text_xs().text_color(rgb(DIM)).child(
                    "说明：支持跨搜索累加勾选多名球员；自动避开国家队链接、分配不重复球衣号、同步 cm_teamsheets/teamsheets/default_teamsheets 三张阵型表与清理租借、并防止合同立即到期（生涯保存存档即持久化，主菜单需点「保存阵容」写入阵容文件）。",
                ));
            }
        }

        let mut list = div().flex().flex_col().gap_1();
        if let Some(ref cat) = self.catalog {
            for &idx in &self.search_results {
                let pl = &cat.players[idx];
                let pid = pl.player_id;
                let is_sel = self.transfer_selected.contains(&pid);
                let pos_str: String = pl
                    .positions
                    .iter()
                    .take(4)
                    .map(|&p| position_name(p))
                    .collect::<Vec<_>>()
                    .join("/");
                let ps_cnt = pl.playstyle_bits().len();
                let psp_cnt = pl.playstyle_plus_bits().len();
                let rp_cnt = pl.role_plus_count();
                let rpp_cnt = pl.role_plusplus_count();
                let inj_tag = if pl.injury > 0 { " [伤]" } else { "" };
                let saved_tag = if self.saved_edits.contains(pid) { " [已保存]" } else { "" };
                let summary = format!(
                    "[{:02}/{:02}] {}{}{}  |  {}  |  {}  |  {}★/{}★  |  状态:{}/5  |  PS:{}+{}  |  角色:{}+/{}++  |  ID:{}",
                    pl.overall,
                    pl.potential,
                    pl.name,
                    inj_tag,
                    saved_tag,
                    pl.team_name,
                    if pos_str.is_empty() { "-" } else { &pos_str },
                    pl.skill_moves + 1,
                    pl.weak_foot,
                    pl.form,
                    ps_cnt,
                    psp_cnt,
                    rp_cnt,
                    rpp_cnt,
                    pid
                );
                let item = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(CARD))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                button(
                                    ElementId::NamedInteger("chkpl".into(), pid as u64),
                                    if is_sel { "☑" } else { "☐" },
                                    is_sel,
                                )
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    if !this.transfer_selected.remove(&pid) {
                                        this.transfer_selected.insert(pid);
                                    }
                                    cx.notify();
                                })),
                            )
                            .child(div().text_sm().text_color(rgb(TEXT)).child(summary)),
                    )
                    .child(
                        row()
                            .child(
                                button(ElementId::NamedInteger("edpl".into(), pid as u64), "编辑", true).on_click(
                                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.load_player_into_editor(idx);
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                button(ElementId::NamedInteger("rpppl".into(), pid as u64), "⬆角色全++", false)
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        let patch = DirectPlayerWrite {
                                            upgrade_roles_plusplus: true,
                                            ..Default::default()
                                        };
                                        this.write_and_persist_player(pid, &patch);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                button(ElementId::NamedInteger("maxpl".into(), pid as u64), "⚡一键99+双5★", false)
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        let patch = DirectPlayerWrite {
                                            overall: Some(99),
                                            potential: Some(99),
                                            all_attrs_99: true,
                                            skill_moves: Some(4),
                                            weak_foot: Some(5),
                                            form: Some(5),
                                            heal_and_clear_cards: true,
                                            ..Default::default()
                                        };
                                        this.write_and_persist_player(pid, &patch);
                                        cx.notify();
                                    })),
                            ),
                    );
                list = list.child(item);
            }
        }

        panel("🔍 内置全内存 TDB 球员数据库浏览器 & 批量转会 (零依赖直读/直改 FC27 内存)")
            .child(div().text_sm().text_color(rgb(DIM)).child(stats))
            .child(top_row)
            .child(pos_filter_card)
            .child(xfer_card)
            .child(list)
    }

    fn render_player_tab(&self, cx: &mut Context<Self>) -> Div {
        let id_row = row()
            .child(
                input_box("inp_pid", "球员ID", &self.player_id_str, self.active_input == ActiveInput::PlayerId)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.active_input = ActiveInput::PlayerId;
                        window.focus(&this.focus, cx);
                        cx.notify();
                    })),
            )
            .child(button("paste_pid", "📋 粘贴 ID", false).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    let text = cx.read_from_clipboard().and_then(|c| c.text());
                    match text.and_then(|t| t.trim().parse::<u32>().ok()) {
                        Some(id) => this.player_id_str = id.to_string(),
                        None => this.push_log("❌ 剪贴板中不是有效的球员ID"),
                    }
                    cx.notify();
                },
            )))
            .child(div().text_sm().text_color(rgb(ACCENT)).child(self.selected_player_label.clone()));

        // PlayStyles 分类
        let mut cat_row = row();
        for cat in ["全部", "射门", "传球", "防守", "控球", "身体", "门将", "生涯"] {
            let active = self.active_category.as_ref() == cat;
            cat_row = cat_row.child(
                button(SharedString::from(format!("cat_{cat}")), cat, active).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.active_category = cat.into();
                        cx.notify();
                    },
                )),
            );
        }

        let mut styles_row = row();
        for d in self.styles.clone() {
            if self.active_category.as_ref() != "全部" && d.category != self.active_category.as_ref() {
                continue;
            }
            let bit = d.bit;
            let normal = self.sel_styles.contains(&bit);
            let plus = self.sel_styles_plus.contains(&bit);
            let label = if plus { format!("★ {}+", d.name) } else { d.name.clone() };
            let mut b = button(ElementId::NamedInteger("ps".into(), bit as u64), label, normal || plus);
            if plus {
                b = b.bg(rgb(GOLD));
            }
            styles_row = styles_row.child(b.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if this.sel_styles_plus.remove(&bit) {
                } else if this.sel_styles.remove(&bit) {
                    this.sel_styles_plus.insert(bit);
                } else {
                    this.sel_styles.insert(bit);
                }
                cx.notify();
            })));
        }

        // 位置
        let max_pos = self.trainer.cfg.database.position_fields.len().max(4);
        let pos_mode_row = row()
            .child(div().text_sm().text_color(rgb(DIM)).child(format!("可用位置 (最多 {max_pos} 个)：")))
            .child(button("pos_app", "追加到空槽位 (保留原位置)", self.append_positions).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.append_positions = true;
                    cx.notify();
                },
            )))
            .child(button("pos_ovr", "覆盖全部位置", !self.append_positions).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.append_positions = false;
                    cx.notify();
                },
            )));

        let mut pos_row = row();
        for &(name, id) in POSITIONS {
            let idx = self.positions.iter().position(|p| *p == id);
            let label = match idx {
                Some(0) if !self.append_positions => format!("{name} (主)"),
                Some(i) => format!("{name} ({})", i + 1),
                None => name.to_string(),
            };
            pos_row = pos_row.child(
                button(ElementId::NamedInteger("pos".into(), id as u64), label, idx.is_some()).on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if let Some(i) = this.positions.iter().position(|p| *p == id) {
                            this.positions.remove(i);
                        } else if this.positions.len() < max_pos {
                            this.positions.push(id);
                        } else {
                            this.push_log(format!("最多选择 {max_pos} 个位置"));
                        }
                        cx.notify();
                    }),
                ),
            );
        }

        // 状态 Form (teamplayerlinks.form 0..5) + 伤病/红黄牌
        let mut form_row = row()
            .child(
                button("fm_en", if self.apply_form { "☑ 修改状态 Form" } else { "☐ 修改状态 Form" }, self.apply_form)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.apply_form = !this.apply_form;
                        cx.notify();
                    })),
            );
        for (v, lbl) in [(0, "0 极差"), (1, "1 差"), (2, "2 偏低"), (3, "3 正常"), (4, "4 良好"), (5, "5 火热")] {
            form_row = form_row.child(
                button(ElementId::NamedInteger("fmv".into(), v as u64), lbl, self.form_val == v).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.form_val = v;
                        this.apply_form = true;
                        cx.notify();
                    },
                )),
            );
        }
        form_row = form_row.child(
            button("heal_pl", "🏥 治愈伤病 + 清红黄牌", self.heal_clear_cards).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.heal_clear_cards = !this.heal_clear_cards;
                    cx.notify();
                },
            )),
        );

        let extra_row = row()
            .child(button("p5s", "永久 5★花式+5★逆足", self.perm_5star).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| { this.perm_5star = !this.perm_5star; cx.notify(); },
            )))
            .child(button("ppot", "潜力 99", self.perm_pot99).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| { this.perm_pot99 = !this.perm_pot99; cx.notify(); },
            )))
            .child(button("povr", "总评 99", self.perm_ovr99).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| { this.perm_ovr99 = !this.perm_ovr99; cx.notify(); },
            )))
            .child(button("pall99", "全部 34 项能力 99", self.perm_all99).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| { this.perm_all99 = !this.perm_all99; cx.notify(); },
            )))
            .child(button("prej", "返老还童 (-5岁)", self.perm_rejuv).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| { this.perm_rejuv = !this.perm_rejuv; cx.notify(); },
            )))
            .child(button("prolepp", "⬆ 角色 + 全升 ++ (role1..9)", self.perm_roles_plusplus).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| { this.perm_roles_plusplus = !this.perm_roles_plusplus; cx.notify(); },
            )))
            .child(
                button(
                    "rep_ps",
                    if self.replace_playstyles_mem { "风格写入：完全覆盖" } else { "风格写入：追加保留原风格" },
                    self.replace_playstyles_mem,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.replace_playstyles_mem = !this.replace_playstyles_mem;
                    cx.notify();
                })),
            );

        let cur_pid = self.player_id();
        let has_tdb_bk = self.saved_edits.contains(cur_pid)
            || self
                .catalog
                .as_ref()
                .is_some_and(|c| c.has_player_backup(cur_pid));
        let actions = row()
            .child(button("write_tdb_mem", "🔥 直接写入游戏内存 TDB (立即生效+自动存档)", true).on_click(
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    let pid = this.player_id();
                    if pid == 0 {
                        this.push_log("❌ 请先输入或在「内存球员库」中选择球员");
                    } else {
                        let patch = this.build_direct_write();
                        this.write_and_persist_player(pid, &patch);
                    }
                    cx.notify();
                }),
            ))
            .child(button("oneclick_rpp", "⬆ 一键该球员角色+全升++", false).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    let pid = this.player_id();
                    if pid == 0 {
                        this.push_log("❌ 请先输入或在「内存球员库」中选择球员");
                    } else {
                        let patch = DirectPlayerWrite {
                            upgrade_roles_plusplus: true,
                            ..Default::default()
                        };
                        this.write_and_persist_player(pid, &patch);
                    }
                    cx.notify();
                },
            )))
            .child(
                danger_button("restore_tdb_pl", "↩ 恢复该球员原厂数据(含风格)", has_tdb_bk).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        let pid = this.player_id();
                        this.restore_single_player(pid);
                        cx.notify();
                    },
                )),
            )
            .child(button("inject_ps2", "⚡ 局内实时注入我方场上全员", false).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    let n: Vec<u32> = this.sel_styles.iter().copied().collect();
                    let p: Vec<u32> = this.sel_styles_plus.iter().copied().collect();
                    let r = this.trainer.apply_playstyles_in_match(&n, &p);
                    this.report(r);
                    cx.notify();
                },
            )))
            .child(
                button("restore_ps2", "↩ 恢复局内默认风格", self.trainer.playstyles_modified()).on_click(
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        let r = this.trainer.restore_playstyles_in_match();
                        this.report(r);
                        cx.notify();
                    }),
                ),
            )
            .child(button("clr_pl", "清空勾选", false).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.sel_styles.clear();
                this.sel_styles_plus.clear();
                this.positions.clear();
                this.apply_form = false;
                this.heal_clear_cards = false;
                this.perm_5star = false;
                this.perm_pot99 = false;
                this.perm_ovr99 = false;
                this.perm_all99 = false;
                this.perm_rejuv = false;
                this.perm_roles_plusplus = false;
                cx.notify();
            })));

        let saved_cnt = self.saved_edits.players.len();
        let auto_on = self.saved_edits.auto_reapply;
        let persist_row = row()
            .child(
                button(
                    "toggle_auto_reapply",
                    if auto_on { "🔄 重启自动重应用：开启" } else { "🔄 重启自动重应用：关闭" },
                    auto_on,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.saved_edits.auto_reapply = !this.saved_edits.auto_reapply;
                    this.persist_saved_edits();
                    this.push_log(if this.saved_edits.auto_reapply {
                        "已开启：下次重启游戏连接修改器时自动重应用已保存的球员修改"
                    } else {
                        "已关闭重启自动重应用 (仍可随时手动重应用或恢复原厂)"
                    });
                    cx.notify();
                })),
            )
            .child(
                button("reapply_saved", format!("🔁 立即重应用已保存修改 ({saved_cnt}人)"), false).on_click(
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.reapply_all_saved(false);
                        cx.notify();
                    }),
                ),
            )
            .child(
                danger_button("restore_all_saved", format!("↩ 恢复全部为原厂 ({saved_cnt}人)"), saved_cnt > 0)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.restore_all_saved_players();
                        cx.notify();
                    })),
            );

        let mut saved_chips = row().child(div().text_xs().text_color(rgb(DIM)).child(if saved_cnt > 0 {
            "已保存修改与原厂快照的球员 (点击载入/恢复)："
        } else {
            "修改球员后将自动保存原厂快照到 fc27_player_edits.toml — 重启游戏不丢失且随时可100%还原原厂"
        }));
        for entry in self.saved_edits.players.iter() {
            let pid = entry.player_id;
            let active = cur_pid == pid;
            let lbl = format!("{} [{}]", entry.name, pid);
            saved_chips = saved_chips.child(
                button(ElementId::NamedInteger("svpl".into(), pid as u64), lbl, active).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.select_saved_player(pid);
                        cx.notify();
                    },
                )),
            );
        }

        let selected_count = self.sel_styles.len() + self.sel_styles_plus.len();
        panel("👤 球员纯内存直改 (41项 PlayStyles+ / 位置1~7 / 状态Form / 34项能力 / 伤病)")
            .child(id_row)
            .child(div().text_sm().text_color(rgb(DIM)).child(format!(
                "比赛风格 PlayStyles (已选 {selected_count} 个) — 点击循环：普通 → ★PlayStyle+ → 取消"
            )))
            .child(cat_row)
            .child(styles_row)
            .child(pos_mode_row)
            .child(pos_row)
            .child(form_row)
            .child(div().text_sm().text_color(rgb(DIM)).child("永久能力与特性选项："))
            .child(extra_row)
            .child(actions)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(CARD))
                    .child(div().text_xs().text_color(rgb(GOLD)).child(
                        "💾 跨重启持久修改 & 原厂备份 (自动保存在同目录 fc27_player_edits.toml)",
                    ))
                    .child(persist_row)
                    .child(saved_chips),
            )
    }

    fn render_career_tab(&self, cx: &mut Context<Self>) -> Div {
        let cm_status = match &self.catalog {
            Some(cat) => match &cat.career_team {
                Some((tid, name)) => format!(
                    "已自动识别当前生涯球队: {name} (ID {tid}) | 青训学院: {} 人",
                    cat.youth_player_ids.len()
                ),
                None => "内存库已加载，但未检测到生涯存档球队 (请先加载进入生涯模式存档后点刷新)".into(),
            },
            None => "尚未加载内存库 — 点击下方执行按钮将自动从 FC27.exe 内存读取当前生涯存档".into(),
        };

        let c = &self.career;
        let squad_row = row()
            .child(button("cm_fm", "💯 全队状态火热 + 士气拉满 + 满比赛经验值 + 满体能 + 治愈伤病清牌", c.team_max_form_and_heal).on_click(
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.career.team_max_form_and_heal = !this.career.team_max_form_and_heal;
                    cx.notify();
                }),
            ))
            .child(button("cm_age", "🛡 全队老将防衰退 (年轻5岁+锁潜力)", c.team_anti_aging).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.career.team_anti_aging = !this.career.team_anti_aging;
                    cx.notify();
                },
            )))
            .child(button("cm_5s", "⭐ 全队 5★花式+5★逆足", c.team_5star_all).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.career.team_5star_all = !this.career.team_5star_all;
                    cx.notify();
                },
            )))
            .child(button("cm_rpp", "⬆ 全队 FC IQ 角色 + 全升 ++", c.team_roles_plusplus).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.career.team_roles_plusplus = !this.career.team_roles_plusplus;
                    cx.notify();
                },
            )))
            .child(button("cm_pot", "🚀 全队潜力拉满 99", c.team_potential_99).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.career.team_potential_99 = !this.career.team_potential_99;
                    cx.notify();
                },
            )))
            .child(button("cm_all99", "👑 全队总评 + 34项能力全 99", c.team_all_99).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.career.team_all_99 = !this.career.team_all_99;
                    cx.notify();
                },
            )))
            .child(button("cm_ps", "✨ 全队批量赋予已选 PlayStyles+", c.team_apply_playstyles).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.career.team_apply_playstyles = !this.career.team_apply_playstyles;
                    cx.notify();
                },
            )));

        let club_row = row()
            .child(button("cm_yth", "🌱 青训学院全员潜力 99 (无衰减)", c.youth_potential_99).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.career.youth_potential_99 = !this.career.youth_potential_99;
                    cx.notify();
                },
            )))
            .child(button("cm_club", "🏛 俱乐部估值 / 盈利 / 青训评级拉满", c.boost_club_rating).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.career.boost_club_rating = !this.career.boost_club_rating;
                    cx.notify();
                },
            )));

        let action_row = row()
            .child(button("run_cm_mem", "🔥 直接写入游戏内存 (立即生效，修改后保存存档即可永久保留)", true).on_click(
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    if this.ensure_catalog_loaded() {
                        let batch = this.career.clone();
                        let ps: Vec<u32> = this.sel_styles.iter().copied().collect();
                        let psp: Vec<u32> = this.sel_styles_plus.iter().copied().collect();
                        let res = match this.catalog.as_mut() {
                            Some(cat) => this.trainer.write_career_batch(cat, &batch, &ps, &psp),
                            None => Err(anyhow::anyhow!("内存数据库未就绪")),
                        };
                        this.report(res);
                    }
                    cx.notify();
                }),
            ))
            .child(button("reload_cm", "🔄 重新扫描生涯存档", false).on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.catalog = None;
                    this.ensure_catalog_loaded();
                    cx.notify();
                },
            )));

        let unlock_xfer = self.trainer.unlock_transfers_enabled;
        let squad_cap = self.trainer.squad_cap_expanded;
        let unlim_coach = self.trainer.unlimited_coach_slots;
        let coach_5star = self.trainer.coach_market_5star;
        let inst_scout = self.trainer.instant_scout_enabled;
        let transfer_panel = panel("🤝 生涯转会 / 球探 / 教练 & 球队上限解除 (实时内存 Hook，无需重载存档)")
            .child(
                row()
                    .child(
                        button(
                            "unlock_xfer",
                            if unlock_xfer {
                                "🔓 去掉转会/签约限制 + 球员兴趣极高：开启"
                            } else {
                                "🔓 去掉转会/签约限制 + 球员兴趣极高 (任意队签传奇/球星)"
                            },
                            unlock_xfer,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_unlock_transfers(!unlock_xfer);
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "expand_squad_cap",
                            if squad_cap {
                                "👥 扩充球队人数上限 (52 → 200人)：开启"
                            } else {
                                "👥 扩充球队人数上限 (52 → 200人)"
                            },
                            squad_cap,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_expand_squad_cap(!squad_cap);
                            this.report(r);
                            cx.notify();
                        })),
                    ),
            )
            .child(
                row()
                    .child(
                        button(
                            "unlim_coach",
                            if unlim_coach {
                                "📋 雇佣教练不限数量 (99 槽位)：开启"
                            } else {
                                "📋 雇佣教练不限数量 (解除槽位限制)"
                            },
                            unlim_coach,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_unlimited_coach_slots(!unlim_coach);
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "coach_5star",
                            if coach_5star {
                                "⭐ 教练市场全员 5★ 能力 (全满星+专家)：开启"
                            } else {
                                "⭐ 教练市场全员 5★ 能力 (4部门满星+专家)"
                            },
                            coach_5star,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_coach_market_5star(!coach_5star);
                            this.report(r);
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "inst_scout",
                            if inst_scout {
                                "🔭 转会名单/全球员瞬间探查完毕：开启"
                            } else {
                                "🔭 转会名单/全球员瞬间探查完毕 (直接谈判)"
                            },
                            inst_scout,
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let r = this.trainer.set_instant_scout(!inst_scout);
                            this.report(r);
                            cx.notify();
                        })),
                    ),
            )
            .child(div().text_xs().text_color(rgb(DIM)).child(
                "转会/球探/教练均为纯内存实时生效，关闭可一键还原。人数扩充解除 52 人签约限制与自动裁员（排兵布阵表引擎硬上限仍为 52 格，超出球员保存在阵容中心）；瞬间探查让候选名单与全库球员立刻显露全部精确属性/身价/周薪，免等报告直接谈判。",
            ));

        let batch_panel = panel("🏆 生涯模式纯内存一键增强 (自动识别我方球队与青训，零 Live Editor 依赖)")
            .child(div().text_sm().text_color(rgb(ACCENT)).child(cm_status))
            .child(div().text_sm().text_color(rgb(DIM)).child("我方全队批量直改："))
            .child(squad_row)
            .child(div().text_sm().text_color(rgb(DIM)).child("青训学院 & 俱乐部直改："))
            .child(club_row)
            .child(action_row);

        div().flex().flex_col().gap_3().child(transfer_panel).child(batch_panel)
    }

    fn render_log_tab(&self, cx: &mut Context<Self>) -> Div {
        let hk_panel = panel("⌨ 游戏内全局快捷键 (不用切出游戏，带提示音)").child(
            row()
                .child(
                    button(
                        "hk_toggle",
                        if self.hotkeys_enabled { "● 全局热键：已启用" } else { "○ 全局热键：已停用" },
                        self.hotkeys_enabled,
                    )
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.hotkeys_enabled = !this.hotkeys_enabled;
                        cx.notify();
                    })),
                )
                .child(div().text_sm().text_color(rgb(TEXT)).child(
                    "F1 冻结/解冻时间 | F2 我方无限体力 | F3 对手零体力 | F4 一键半场 | F5 我方99属性 | F6 无犯规无伤病",
                )),
        );

        let mut log_panel = panel("📝 实时操作日志");
        for l in self.log.iter().rev() {
            log_panel = log_panel.child(div().text_xs().text_color(rgb(DIM)).child(l.clone()));
        }

        div().flex().flex_col().gap_3().child(hk_panel).child(log_panel)
    }
}

impl Render for TrainerApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let attached = self.trainer.is_attached();

        let header = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .p_3()
            .rounded_lg()
            .bg(rgb(CARD))
            .child(
                row()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(ACCENT))
                            .child("FC 27 独立修改器"),
                    )
                    .child(
                        button("attach", if attached { "重新连接" } else { "连接 FC27.exe" }, !attached).on_click(
                            cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.catalog = None;
                                let r = this.trainer.attach();
                                let ok = r.is_ok();
                                this.report(r);
                                this.refresh_match_status();
                                if ok && this.saved_edits.auto_reapply && !this.saved_edits.players.is_empty() {
                                    this.pending_auto_reapply = true;
                                    this.reapply_all_saved(true);
                                }
                                cx.notify();
                            }),
                        ),
                    )
                    .child(button("refresh", "刷新", false).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.refresh_match_status();
                        cx.notify();
                    })))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(if attached { ACCENT } else { DIM }))
                            .child(if attached { "● 已连接" } else { "○ 未连接" }),
                    ),
            )
            .child(div().text_sm().text_color(rgb(TEXT)).child(self.match_status.clone()));

        let tabs = row()
            .child(button("tab_m", "⚽ 比赛控制", self.tab == Tab::Match).on_click(cx.listener(|t, _, _, cx| {
                t.tab = Tab::Match;
                cx.notify();
            })))
            .child(button("tab_db", "🔍 内存球员库", self.tab == Tab::Browser).on_click(cx.listener(|t, _, _, cx| {
                t.tab = Tab::Browser;
                cx.notify();
            })))
            .child(button("tab_p", "👤 球员编辑", self.tab == Tab::Player).on_click(cx.listener(|t, _, _, cx| {
                t.tab = Tab::Player;
                cx.notify();
            })))
            .child(button("tab_c", "🏆 生涯模式", self.tab == Tab::Career).on_click(cx.listener(|t, _, _, cx| {
                t.tab = Tab::Career;
                cx.notify();
            })))
            .child(button("tab_l", "⌨ 热键 / 日志", self.tab == Tab::Log).on_click(cx.listener(|t, _, _, cx| {
                t.tab = Tab::Log;
                cx.notify();
            })));

        let body = match self.tab {
            Tab::Match => self.render_match_tab(cx),
            Tab::Browser => self.render_browser_tab(cx),
            Tab::Player => self.render_player_tab(cx),
            Tab::Career => self.render_career_tab(cx),
            Tab::Log => self.render_log_tab(cx),
        };

        let latest = self.log.last().cloned().unwrap_or_default();
        let footer = div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(rgb(CARD))
            .text_xs()
            .text_color(rgb(DIM))
            .child(format!("最新日志：{latest}"));

        div()
            .id("root")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .child(header)
            .child(tabs)
            .child(body)
            .child(footer)
    }
}

const EMBEDDED_CONFIG: &str = include_str!("../trainer.toml");

fn load_config() -> Config {
    let mut candidates = vec![std::path::PathBuf::from("trainer.toml")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("trainer.toml"));
        }
    }
    for p in &candidates {
        if p.exists() {
            if let Ok(c) = Config::load(p) {
                return c;
            }
        }
    }
    // 找不到外部 trainer.toml 时自动回退到内置默认配置，实现单文件 exe 直接双击运行
    toml::from_str(EMBEDDED_CONFIG).expect("内置默认配置解析失败")
}

fn show_error_dialog(title: &str, body: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let to_wide = |s: &str| -> Vec<u16> { OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect() };
    let t = to_wide(title);
    let b = to_wide(body);
    unsafe {
        MessageBoxW(std::ptr::null_mut(), b.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("FC27 修改器发生异常:\n{info}");
        let _ = std::fs::write("fc27_trainer_crash.log", &msg);
        show_error_dialog("FC27 修改器启动/运行错误", &msg);
    }));
}

fn run_scan(cfg: &Config, a: &[String]) -> anyhow::Result<()> {
    use scanner::*;
    let p = process::GameProcess::attach(&cfg.process_name, &cfg.module_name)?;
    let num = |i: usize| -> anyhow::Result<f64> { Ok(a.get(i).ok_or_else(|| anyhow::anyhow!("缺少参数"))?.parse()?) };
    let addr = |i: usize| -> anyhow::Result<usize> {
        let s = a.get(i).ok_or_else(|| anyhow::anyhow!("缺少地址"))?;
        Ok(usize::from_str_radix(s.trim_start_matches("0x"), 16)?)
    };
    match a.first().map(|s| s.as_str()) {
        Some("new") => {
            let t = std::time::Instant::now();
            let st = first_scan(&p, VType::parse(&a[1])?, num(2)?, num(3)?)?;
            println!("用时 {:?}", t.elapsed());
            show(&p, &st, 30);
            st.save()?;
        }
        Some("next") => {
            let mut st = ScanState::load()?;
            let f = match a.get(1).map(|s| s.as_str()) {
                Some("range") => Filter::Range(num(2)?, num(3)?),
                Some("changed") => Filter::Changed,
                Some("unchanged") => Filter::Unchanged,
                Some("increased") => Filter::Increased,
                Some("decreased") => Filter::Decreased,
                Some("ratio") => Filter::Ratio(num(2)?, num(3)?, num(4)?),
                _ => anyhow::bail!("未知过滤器"),
            };
            next_scan(&p, &mut st, f);
            show(&p, &st, 30);
            st.save()?;
        }
        Some("show") => show(&p, &ScanState::load()?, a.get(1).and_then(|s| s.parse().ok()).unwrap_or(50)),
        Some("hist") => ratio_hist(&p, &ScanState::load()?, num(1)?),
        Some("whatwrites") => {
            let at = addr(1)?;
            let len = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(4u8);
            let secs = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(3u64);
            let hits = debugwatch::find_writers(&p, at, len, secs)?;
            for (rip, h) in &hits {
                let rip = *rip as usize;
                let rel = if rip >= p.module_base && rip < p.module_base + p.module_size {
                    format!("FC27.exe+{:#X}", rip - p.module_base)
                } else {
                    "模块外".into()
                };
                println!("RIP={rip:#X} ({rel}) 命中 {} 次  {}", h.count, h.regs);
            }
        }
        Some("read") => {
            let at = addr(2)?;
            match VType::parse(&a[1])? {
                VType::F32 => println!("{}", p.read::<f32>(at)?),
                VType::I32 => println!("{}", p.read::<i32>(at)?),
                VType::F64 => println!("{}", p.read::<f64>(at)?),
            }
        }
        Some("write") => {
            let at = addr(2)?;
            let v = num(3)?;
            match VType::parse(&a[1])? {
                VType::F32 => p.write::<f32>(at, v as f32)?,
                VType::I32 => p.write::<i32>(at, v as i32)?,
                VType::F64 => p.write::<f64>(at, v)?,
            }
            println!("已写入");
        }
        _ => anyhow::bail!("用法: scan new|next|show|read|write"),
    }
    Ok(())
}

fn run_diag(cfg: Config) {
    println!("== FC27 独立修改器 v0.3 诊断 ==");
    let p = match process::GameProcess::attach(&cfg.process_name, &cfg.module_name) {
        Ok(p) => p,
        Err(e) => {
            println!("[连接] 失败: {e}");
            return;
        }
    };
    println!(
        "[连接] PID={} 基址={:#X} 大小={:#X} ({} MB)",
        p.pid,
        p.module_base,
        p.module_size,
        p.module_size >> 20
    );
    let t = std::time::Instant::now();
    match p.aob_scan(&cfg.freeze_timer.signature) {
        Ok(a) => {
            let patch_addr = (a as i64 + cfg.freeze_timer.offset) as usize;
            let cur: u8 = p.read(patch_addr).unwrap_or(0);
            println!(
                "[冻结时间 AOB] 找到 @ {:#X} (FC27.exe+{:#X}), 当前字节={:#04X} (用时 {:?})",
                patch_addr,
                patch_addr - p.module_base,
                cur,
                t.elapsed()
            );
        }
        Err(e) => println!("[冻结时间 AOB] {e}"),
    }
    let gp_addr = trainer::resolve_gameplay_ptr(&p, &cfg);
    println!(
        "[g_Gameplay] 指针位于 {gp_addr:#X} (FC27.exe+{:#X})",
        gp_addr.saturating_sub(p.module_base)
    );
    match trainer::read_match_info_raw(&p, gp_addr, &cfg.stamina, &cfg.stamina.team_mode) {
        Some(info) => println!("[比赛状态] {}", info.format_summary()),
        None => println!("[比赛状态] 无法读取 (未进入比赛)"),
    }
    let db_addr = tdb::resolve_fifa_db_ptr(&p, &cfg);
    println!(
        "[g_FifaDatabase] 指针位于 {db_addr:#X} (FC27.exe+{:#X})",
        db_addr.saturating_sub(p.module_base)
    );
    let t2 = std::time::Instant::now();
    match tdb::PlayerCatalog::load(&p, &cfg) {
        Ok(cat) => {
            let clubs_cnt = cat.teams.iter().filter(|t| !t.is_national && !t.is_special).count();
            let fa_cnt = cat
                .players
                .iter()
                .filter(|pl| pl.team_id == FREE_AGENTS_TEAM_ID)
                .count();
            println!(
                "[内存 TDB] 成功！共 {} 张表, 加载 {} 名球员, 可选俱乐部 {} 支, 自由球员 {} 人, 青训 {} 人 (用时 {:?})",
                cat.total_tables,
                cat.players.len(),
                clubs_cnt,
                fa_cnt,
                cat.youth_player_ids.len(),
                t2.elapsed()
            );
            if let Some((tid, ref name)) = cat.career_team {
                println!("[生涯球队] {name} (ID={tid})");
            }
            for pl in cat.players.iter().take(5) {
                println!(
                    "  OVR={:2} POT={:2} Form={}/5 | {:24} | {:16} (tid={}) | ID={}",
                    pl.overall, pl.potential, pl.form, pl.name, pl.team_name, pl.team_id, pl.player_id
                );
            }
        }
        Err(e) => println!("[内存 TDB] {e}"),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_cli = args.iter().any(|a| a == "--diag") || args.first().map(|s| s.as_str()) == Some("scan");
    if is_cli {
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    } else {
        install_panic_hook();
    }
    let cfg = load_config();
    if args.iter().any(|a| a == "--diag") {
        run_diag(cfg);
        return;
    }
    if args.first().map(|s| s.as_str()) == Some("scan") {
        if let Err(e) = run_scan(&cfg, &args[1..]) {
            println!("错误: {e}");
        }
        return;
    }
    gpui_platform::application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1100.), px(820.)), cx);
        cx.open_window(
            WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
            |_, cx| cx.new(|cx| TrainerApp::new(cfg, cx)),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
