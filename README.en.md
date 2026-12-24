# EA SPORTS FC 27 Standalone Offline Trainer (Rust + GPUI)

<p align="center">
  <a href="README.md">简体中文</a> | <strong>English</strong>
</p>

> 🤖 **Developed and reverse-engineered with [Google Antigravity (AGY)](https://antigravity.google/).**
>
> ⚠️ **Offline single-player modes only** (Kick Off / Manager Career / Player Career). Never use in Ultimate Team or any online mode.

Built from full static reverse engineering and live verification against **`FC27.exe` v27.0.9383086**. **100% standalone single-file executable with zero external dependencies** — no Live Editor, no Cheat Engine, no external config files, and no Lua scripts required. Everything runs directly via **pure Rust memory access + a built-in EA TDB database engine (including Huffman string decoding)** in milliseconds, with clean restore/undo support.

## Features (6 Tabs)

### 1. `⚽ Match Controls` (Real-Time In-Memory)
- **Match Clock**: Freeze / unfreeze match time `[F1]` (`MatchClock::Update` single-byte patch), clock speed multiplier (`0.25x ~ 4.0x`), jump to any minute, trigger half end `[F4]`.
- **Stamina & Fatigue**: Infinite stamina for your team `[F2]` (auto-detects human-controlled side, or manually choose Home / Away / Both), drain opponent stamina to zero `[F3]` (with full athletic debuff and clean restore), global fatigue multiplier (`0x ~ 3.0x`).
- **Substitutions & Bench**: **Unlimited in-match substitutions (unlimited subs & sub windows)** and **expand match bench size to 9** across all offline modes.
- **Score / Rules / Live Boosts**: Live home/away score `±1`, no-rules mode (no fouls / offsides / bookings / injuries) `[F6]` with restore, 99 all attributes for your team `[F5]` with restore, 5★ skill moves for your team (synced with ANT animation blackboard), in-match PlayStyles+ injection, global House Rules attribute delta.
- **Advanced & Fun Modifiers**:
  - Zero kick / pass error (`DebugFlags + 0x18`)
  - Force shot corner lock — left / right (`DebugFlags + 0xC40`)
  - Disable CPU goalkeeper rush (`DebugFlags + 0x563`)
  - Always show penalty kick aiming overlay (`DebugFlags + 0x566`)
  - Disable goals per team (`MatchRules + 0x17E0 / +0x17E8` + `CheckerGoalScored` hook)
  - Next-goal golden goal per team (`MatchRules + 0x16C8 / +0x16C9`)
  - Goal score multiplier per team (`1x ~ 10x`)
  - Live CPU difficulty switch — Beginner to Legendary (`MatchData + 0xFF2C`)

### 2. `🎥 Camera & Stadium` (Direct Memory)
- Live telemetry for current camera name (`CameraSystem + 0xB0`), transition duration (`+0x68`), stadium ID (`MatchData + 0xFF04`), and half length (`+0xFF24`).
- Adjust camera transition blend speed (`0.0s` instant cut to `5.0s` cinematic slow pan).
- Director look-at override (`CameraSystem + 0x90 / +0xA0`): pitch overview / penalty boxes / touchline presets, live `X / Height / Z` nudging, and one-click reset to ball tracking.

### 3. `🔍 In-Memory Player Database & Batch Transfer` (Built-In TDB Engine)
- Resolves `FifaDatabase` directly through EA's `ServiceLocator` hash table and decodes compressed names with a built-in byte-level **Huffman decoder**, loading **22,000+ live players**, **780+ clubs**, and **430+ Free Agents / Icons** in ~220 ms (with automatic club vs. national/special team link disambiguation).
- Multi-term fuzzy search by **player name, club name, or Player ID**, plus one-click filters for **Career Squad Only** and **Free Agents Only**.
- **🚚 Batch Player Transfer (Direct TDB RAM Write)**:
  - Multi-select players across different searches and filters (`☐ / ☑`, Select All Filtered).
  - Transfer selected players in one click to **Your Career Club**, **Free Agents (Release)**, or **any searchable club**.
  - Automatically assigns unique jersey numbers, safely syncs `cm_teamsheets` & `default_teamsheets` (auto-fills starting XI holes from bench), clears active `playerloans`, and safeguards contract expiry / retirement flags.
  - Includes **↩ one-click lossless undo** for the last batch transfer.
- Per-row quick actions: **Edit**, **⬆ Roles to ++** (upgrade FC IQ `Role+` to `Role++`), and **⚡ 99 OVR + 5★/5★**.

### 4. `👤 Player Editor` (Direct TDB RAM Write + Persistent Snapshots & Restore)
- All 41 authentic FC 27 PlayStyles & PlayStyle+ (bit-exact split across `trait1/trait2` and `icontrait1/icontrait2`, append or overwrite mode).
- Usable positions `preferredposition1~7` (append to free slots or overwrite).
- **FC IQ Role Proficiency Upgrade**: one-click upgrade of all `Role+` entries in `role1..9` to `Role++`.
- **Live Career Form / Morale / Match XP Sync**: writing Form (`0..5`) or Heal/Clear Cards updates live Career managers (Form, Morale, Match Active XP, Fitness, Suspensions) and triggers `DynamicOverallManager` to recalculate green arrows and attribute boosts immediately.
- Permanent **5★ Skill Moves + 5★ Weak Foot**, 99 Potential, 99 Overall, **all 34 individual attributes to 99**, and Rejuvenate (`-5` years).
- **Cross-Restart Persistence & Factory Restore**: saves pre-edit factory snapshots to `fc27_player_edits.toml` alongside the exe, supports auto-reapply on restart, and restores individual or all edited players back to original factory values anytime.

### 5. `🏆 Career Mode` (Squad / Youth / Club Batch RAM Write + Live Rule Hooks)
- Auto-detects your current Career Mode club (`cm_teamsheets`) and youth academy roster (`career_youthplayers`).
- **One-Click Squad & Club RAM Writes**:
  - Max squad Form (`5/5`) + max Morale + **max Match Experience (`Excellent`)** + full fitness / heal injuries / clear cards + live dynamic overall green-arrow recalculation.
  - Squad anti-aging, 5★/5★, **FC IQ Roles `+` → `++`**, 99 Potential, 99 all 34 attributes, batch PlayStyles+, Youth Academy 99 Potential, and maxed club worth / profitability / youth development ratings.
- **Real-Time Career Rule Hooks (no save reload required, toggle off to restore)**:
  - **Unlock Transfers & Max Player Interest**: bypasses refusal, league-tier rejection, strict transfers, one-club player, rival, core player, and blocked talks, while forcing player interest to **Very High** for the user's club only.
  - **Expand Squad Size Cap (`52 → 200`)** with bounds protection for the 52-player sorted cache.
  - **Unlimited Coach Slots (`99`)** & **5★ Coach Market**.
  - **Instant Full Scout Knowledge**: newly shortlisted or browsed players immediately show exact ratings and are ready for direct contract negotiation.

### 6. `⌨ Hotkeys & Logs`
- Global in-game hotkeys `F1`–`F6` with audio beep feedback (no Alt-Tab needed) and live activity log.

## Download & Run

### Option 1: Direct Single-File Download (Recommended)
Download the latest single-file **`fc27_trainer.exe`** directly from [GitHub Releases](https://github.com/qpb8023/fc27-trainer/releases) and double-click to run — no extraction and no external config files needed.

> 💡 Default offsets and AOB signatures are embedded inside `fc27_trainer.exe`. Placing an external `trainer.toml` next to the exe is completely optional and only needed if you ever want to override offsets manually after a future game patch.

### Option 2: Build from Source

```powershell
# Build standalone single-file release binary
cargo build --release

# Launch GPUI trainer
.\target\release\fc27_trainer.exe

# CLI diagnostics (verify timer AOB / g_Gameplay / live TDB player catalog)
.\target\release\fc27_trainer.exe --diag
```

### Publishing a New Release (Automated Single-File CI)

Push a semantic version tag (e.g. `v0.3.24`) to trigger GitHub Actions to build and publish `fc27_trainer.exe` and `SHA256SUMS.txt` automatically:

```powershell
git tag v0.3.24
git push origin v0.3.24
```

## Credits

- Developed with: **Google Antigravity (AGY)**
- Tech Stack: Rust + [GPUI](https://www.gpui.rs/) + Win32 Memory API + Static Reverse Engineering (`FC27.exe`)
