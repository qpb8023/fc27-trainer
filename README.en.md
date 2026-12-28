# EA SPORTS FC 27 Standalone Offline Trainer

<p align="center">
  <a href="README.md">简体中文</a> | <strong>English</strong>
</p>

> 🤖 **Developed with [Google Antigravity (AGY)](https://antigravity.google/).**
>
> ⚠️ **Offline single-player modes only** (Kick Off / Manager Career / Player Career). Do not use in Ultimate Team or any online mode.

A lightweight, standalone desktop trainer for **EA SPORTS FC 27**. **Single-file portable executable with zero external dependencies** — no Live Editor, no Cheat Engine, no scripts, and no extra config files required. Just double-click and play.

## Highlights

- **Zero-Click Auto-Attach**: Automatically detects and connects to the running game, and seamlessly reconnects whenever you restart the game.
- **Built-In One-Click Hot-Update**: Automatically checks GitHub Releases on startup and lets you download, verify, replace, and restart to the latest version in one click.
- **Portable Single File**: Everything is bundled into a single `fc27_trainer.exe` with no installation needed.
- **Safe & Reversible**: Every live toggle restores cleanly when turned off; edited players automatically keep factory snapshots so you can carry edits across restarts or restore original stats anytime.

## Features

### 1. ⚽ Match Controls (Real-Time)
- **Match Clock**: Freeze / unfreeze match time `[F1]`, adjust clock speed (`0.25x ~ 4.0x`), jump to any minute, or end the current half instantly `[F4]`.
- **Stamina & Pressing**: Infinite stamina for your team `[F2]` (auto-detects your side or choose Home/Away), drain opponent stamina to zero `[F3]`, fatigue multiplier, and **Relentless Pressing Mode** for continuous high-intensity team press without spamming D-Pad tactics.
- **Substitutions & Bench**: **Unlimited in-match substitutions (unlimited subs & windows)** and **expanded 9-player match bench**.
- **Biased Referee (One-Sided)**: Three independent switches favoring your team while keeping normal calls against the opponent — **No Cards for Your Team**, **No Fouls Called on Your Team**, and **Instant Penalty on Any Opponent Contact in Their Box**.
- **Score & Team Boosts**: Live score controls for your team and the opponent, 99 attributes for your squad `[F5]`, 5★ skill moves for your team, and live PlayStyles / PlayStyle+ injection.
- **Fun Match Modifiers**:
  - Zero shooting & passing error
  - Lock shots to the left or right corner
  - Disable CPU goalkeeper rush
  - Always-on penalty aiming guide
  - Block goals per side, next-goal golden goal, goal score multipliers (`1x ~ 10x`)
  - Switch CPU difficulty live (Beginner to Legendary)

### 2. 🔍 Player Browser & Batch Transfer
- Loads all **22,000+ players** and **780+ clubs** directly from the running game in under a second.
- **Powerful Filtering**: Search by name, club, or ID; filter by **Icon / Hero / Hall of Fame / Standard EA** origin; filter by Career Squad or Free Agents; and filter by grouped positions (**All / Main / Alternate** across Defenders, Midfielders, and Attackers).
- **Clear Player Cards**: Displays Overall/Potential, origin badge, height (cm), club, positions, skill/weak-foot stars, form, PlayStyles, and FC IQ roles.
- **Batch Player Transfer**: Multi-select players across searches and transfer them in one click to your Career club, any club, or Free Agents — automatically assigns unique jersey numbers, syncs team sheets, and supports **one-click undo**.

### 3. 👤 Player Editor (Clean Per-Group Apply + Factory Restore)
Organized into 4 focused sub-tabs (**Stats & Form / Positions / PlayStyles / Saved Snapshots**) so options and apply actions stay completely clear:
- **Stats & Roles**: 99 Overall, 99 Potential, all 34 attributes to 99, permanent 5★/5★, one-click FC IQ Role `+` to `++` upgrade, rejuvenate (`-5` years), plus quick 1-click presets.
- **Form, Playing Time & 7-Item Morale**: Set Match Form (Worst to Excellent), heal injuries and clear bookings, change an individual player's **Career Squad Role** (Crucial / Important / Rotation / Sporadic / Prospect), and view/edit all **7 live morale metrics** (Team Performance / Player Performance / Contract Wage / Contract Length / Squad Role / Playing Time / Overall Morale).
- **Positions**: Append or overwrite up to 7 usable positions (including main position so players never lose rating out of position).
- **PlayStyles**: Toggle any FC 27 PlayStyle (normal or gold PlayStyle+) in append or overwrite mode.
- **Persistent Snapshots & Restore**: Automatically stores pre-edit factory data locally so edits persist across restarts and can be reverted individually or all at once.

### 4. 🏆 Career Mode
- **Instant Rule Switches (toggle on to activate, toggle off to restore)**:
  - **Always Excellent Match Form (+2 OVR Lock)**: Immediately maxes squad form to top tier (+2 OVR) and locks post-match decay so benched stars never drop to `-2 OVR`
  - Remove transfer/signing restrictions and maximize player interest for your club (sign Icons and superstars even in lower leagues)
  - **Always Willing to Renew Contract**: Removes "not willing to negotiate a contract", 180-day renewal cooldown, and move-request blocks so you can renew any squad player anytime
  - Expand squad size limit (`52 → 200` players without forced releases)
  - Unlimited coach slots (`99`) and 5★ expert coach market
  - Instant full scouting knowledge on all players for immediate contract talks
- **7-Item Live Morale Monitor & Split Controls**: Displays real-time squad average and min/max for **Team Performance, Player Performance, Contract Wage, Contract Length, Squad Role, Playing Time, and Overall Morale**, with per-item value editing, per-item lock-at-92 switches, plus one-click lock-all / unlock-all.
- **Squad Roles & Batch Boosts**: Change your entire squad's playing-time role (**Crucial / Important / Rotation / Sporadic / Prospect**) in one click; auto-detects your Career squad and youth academy for one-click max form/morale/match XP/fitness, injury healing, anti-aging, 5★/5★, Role `++`, 99 Potential/Attributes, Youth Academy 99 Potential, and maxed club ratings.

### 5. ⌨ In-Game Hotkeys
Toggle key match features without Alt-Tabbing (with audio beep feedback):
- `F1` Freeze / Unfreeze Match Clock
- `F2` Infinite Stamina (Your Team)
- `F3` Zero Opponent Stamina
- `F4` End Current Half
- `F5` 99 Squad Attributes

## Download & Run

### Direct Download (Recommended)
Download **`fc27_trainer.exe`** from [GitHub Releases](https://github.com/qpb8023/fc27-trainer/releases) and double-click to launch. Future updates can be installed directly inside the app via the built-in hot-update button.

### Build from Source

```powershell
# Build standalone release executable
cargo build --release

# Run trainer
.\target\release\fc27_trainer.exe
```

## Credits

- Developed with: **Google Antigravity (AGY)**
- Tech Stack: Rust + [GPUI](https://www.gpui.rs/)
