# EA SPORTS FC 27 Standalone Offline Trainer (Rust + GPUI)

<p align="center">
  <a href="README.md">简体中文</a> | <strong>English</strong>
</p>

> 🤖 **Developed and reverse-engineered with [Google Antigravity (AGY)](https://antigravity.google/).**
>
> ⚠️ **Offline single-player modes only** (Kick Off / Manager Career / Player Career). Never use in Ultimate Team or any online mode.

Built from full static reverse engineering and live verification against **`FC27.exe` v27.0.9383086**. **100% standalone with zero external dependencies** — no Live Editor, no Cheat Engine, and no external Lua scripts required. Everything runs directly via **pure Rust memory access + a built-in EA TDB database engine (including Huffman string decoding)** in milliseconds.

## Features (6 Tabs)

### 1. `⚽ Match Controls` (Real-Time In-Memory)
- **Match Clock**: Freeze / unfreeze match time `[F1]` (`MatchClock::Update` single-byte patch), clock speed multiplier (`0.25x ~ 4.0x`), jump to any minute, trigger half end `[F4]`.
- **Stamina & Fatigue**: Infinite stamina for your team `[F2]` (auto-detects human-controlled team), drain opponent stamina to zero `[F3]`, global fatigue multiplier (`0x ~ 3.0x`).
- **Score / Rules / Live Boosts**: Live home/away score `±1`, no-rules mode (no fouls / offsides / bookings / injuries) `[F6]` with restore, 99 all attributes for your team `[F5]` with restore, 5★ skill moves for your team, in-match PlayStyles+ injection, global House Rules attribute delta.
- **Advanced & Fun Modifiers**:
  - Zero kick / pass error (`DebugFlags + 0x18`)
  - Force shot corner lock — left / right (`DebugFlags + 0xC40`)
  - Disable CPU goalkeeper rush (`DebugFlags + 0x563`)
  - Always show penalty kick aiming overlay (`DebugFlags + 0x566`)
  - Disable goals per team (`MatchRules + 0x17E0 / +0x17E8`)
  - Next-goal golden goal per team (`MatchRules + 0x16C8 / +0x16C9`)
  - Goal score multiplier per team (`1x ~ 10x`)
  - Live CPU difficulty switch — Beginner to Legendary (`MatchData + 0xFF2C`)

### 2. `🎥 Camera & Stadium` (Direct Memory)
- Live telemetry for current camera name (`CameraSystem + 0xB0`), transition duration (`+0x68`), stadium ID (`MatchData + 0xFF04`), and half length (`+0xFF24`).
- Adjust camera transition blend speed (`0.0s` instant cut to `5.0s` cinematic slow pan).
- Director look-at override (`CameraSystem + 0x90 / +0xA0`): pitch overview / penalty boxes / touchline presets, live `X / Height / Z` nudging, and one-click reset to ball tracking.

### 3. `🔍 In-Memory Player Database` (Built-In TDB Engine)
- Resolves `FifaDatabase` directly through EA's `ServiceLocator` hash table and decodes compressed names with a built-in byte-level **Huffman decoder**, loading **22,000+ live players** (including localized team names and Icon/edited names) in ~275 ms.
- Multi-term fuzzy search by **player name, club name, or Player ID**, plus a one-click filter for your active Career Mode squad.
- One-click **99 OVR + 99 POT + 5★/5★** direct RAM write, or click **Edit** to load the player's existing positions and PlayStyles/PlayStyle+ into the editor.

### 4. `👤 Player Editor` (Direct TDB RAM Write + In-Match Injection)
- All 41 authentic FC 27 PlayStyles & PlayStyle+ (bit-exact split across `trait1/trait2` and `icontrait1/icontrait2`, append or overwrite mode).
- Usable positions `preferredposition1~7` (append to free slots or overwrite).
- **Player Form (`0..5`)** and **one-click heal injury / clear red & yellow cards** (direct write to `teamplayerlinks`).
- Permanent **5★ Skill Moves + 5★ Weak Foot**, 99 Potential, 99 Overall, **all 34 individual attributes to 99**, and Rejuvenate (`-5` years).
- Writes directly to live game memory immediately, plus supports in-match injection for your active starting XI.

### 5. `🏆 Career Mode` (Squad / Youth / Club Batch RAM Write)
- Auto-detects your current Career Mode club from `cm_teamsheets` and your youth academy roster from `career_youthplayers`.
- One-click squad max Form (`5/5`) + heal injuries + clear cards.
- One-click squad anti-aging, 5★/5★, 99 Potential, 99 all 34 attributes, and batch PlayStyles+ assignment.
- One-click youth academy 99 Potential (clears potential variance/swing) and maxed club worth / profitability / youth development ratings.

### 6. `⌨ Hotkeys & Logs`
- Global in-game hotkeys `F1`–`F6` with audio beep feedback (no Alt-Tab needed) and live activity log.

## Download & Run

### Option 1: Prebuilt Windows Binary (Recommended)
Download the latest `fc27_trainer-v*-windows-x64.zip` (includes `fc27_trainer.exe` and `trainer.toml`) from [GitHub Releases](https://github.com/qpb8023/fc27-trainer/releases), extract it, and run `fc27_trainer.exe`.

### Option 2: Build from Source

```powershell
# Build release binary
cargo build --release
Copy-Item -Force trainer.toml target\release\trainer.toml

# Launch GPUI trainer
cd target\release
.\fc27_trainer.exe

# CLI diagnostics (verify timer AOB / g_Gameplay / live TDB player catalog)
.\fc27_trainer.exe --diag
```

### Publishing a New Release (Automated CI)

Push a semantic version tag (e.g. `v0.3.1`) to trigger GitHub Actions to build, package, and publish the Windows release automatically:

```powershell
git tag v0.3.1
git push origin v0.3.1
```

## Credits

- Developed with: **Google Antigravity (AGY)**
- Tech Stack: Rust + [GPUI](https://www.gpui.rs/) + Win32 Memory API + Static Reverse Engineering (`FC27.exe`)
