# Main-hand swing timer — feature plan

Status: proposed, not implemented. The first release should prioritize a responsive, useful main-hand countdown with honest uncertainty over an apparently precise but incorrect attack clock.

## 1. What the player sees

Add a **Swing timer** control on Damage Tracker and a setting to open its independent desktop window at startup. Reuse the existing undocked combat-window pattern. It follows the active character even when the main application is displaying another page. No secondary-hand or ranged countdown is required.

Default floating window: approximately 300 × 75 px, resizable, movable, always-on-top toggle, saved position and scale. Controls are available from a compact menu so they do not consume the progress bar's space.

```text
 Valmonk  ·  Tranquil Staff           100% haste
 ━━━━━━━━━━━━━━━━━━━─────────────   ~0.84s
 Estimated next main-hand round        [⋮]
```

The bar fills toward the next predicted attack round, briefly flashes when a round is observed, and resets. Use the current theme and contrasting elapsed/remaining colors. Include a visible confidence state (locked, estimated, syncing, or idle), accessible text, and a reduced-motion option. Do not show fabricated accuracy: the countdown is an estimate, not a server timer; one decimal place is sufficient. When a predicted round passes without evidence, show **Ready / waiting for swing** rather than visibly inventing repeated attacks. After a bounded loss-of-signal interval, fade to idle. An optional small tick on the bar represents the expected timing reference; it does not send input to EQ.

Settings and quick controls:

- Current weapon, item delay, known level, equipment snapshot age and detected worn haste; allow the player to override stale/missing values. Reset to automatic equipment when the next confirmed inventory snapshot is appropriate, or explicitly clear the override.
- Spell/song haste and v2 haste fields with a combined effective haste total, a manual total-haste override, and a cap badge. Distinguish inferred buffs from manually confirmed values.
- Resync (next qualifying main-hand attack anchors the timer), pause/show, dock/undock, resize, always-on-top and position lock. No global keyboard hook or automated action is needed.

## 2. Timing mechanics

The [P99 Haste Guide](https://wiki.project1999.com/Haste_Guide) defines the weapon delay unit as 100 ms. Haste increases attack frequency rather than subtracting a percentage of the original interval.

```text
ordinary haste = highest worn haste + highest v1 spell/song/click haste + highest v2 haste
effective haste = min(ordinary haste, level cap)
main-hand period in milliseconds = 100 × weapon delay / (1 + effective haste / 100)
```

Values above use percentage points. Same-category effects are not additive. Do not treat worn haste on three items as three additive effects. P99's classic-era v2 bard songs contribute within the normal cap; no Luclin-era v3 overhaste in this initial model. Keep full fractional precision internally instead of rounding weapon delay to an integer or advancing by a rounded seconds value.

| Level | Maximum ordinary haste |
|---|---:|
| 1–30 | 50% |
| 31–50 | 74% |
| 51–54 | 84% |
| 55–59 | 94% |
| 60 | 100% |

Examples at level 60:

| Base delay | Effective haste | Predicted period |
|---:|---:|---:|
| 20 | 0% | 2.000s |
| 20 | 36% | 1.471s |
| 25 | 70% | 1.471s |
| 30 | 100% | 1.500s |
| 42 | 100% | 2.100s |

The guide reports a possible minimum delay of five delay units, with an explicit uncertainty note; old [minimum-delay discussions](https://www.project1999.com/forums/showthread.php?t=40864) disagree. Do not present a floor as settled or build an exact minimum-delay claim into the initial implementation. Ordinary weapon periods above that edge case are the initial acceptance target. Validate exceptional fast weapons, slow/debuff behavior, Hundred Hands disciplines and their stacking/ordering against P99 observations before extending the model. The [Monk class page](https://wiki.project1999.com/Monk) documents level- and race-dependent unarmed ratios; unarmed or epic-modified fist delay needs a reviewed resolver or manual delay until verified. Monk epic click haste is a distinct question from the epic's fist damage/delay effect.

The existing DPS calculator in `src/app/dps-calculator/model.ts` already calculates haste and effective delay, but presently groups levels 51–59 into a 94% cap and rounds to a whole delay unit. Before sharing that exact logic, test the 51–54 boundary and fractional intervals. Introduce a shared, reviewed timing mechanic with cross-language golden cases if both the Rust live model and calculator need it. Changing the calculator's other projected DPS behavior is outside this feature unless separately verified and approved.

## 3. What the log can (and cannot) establish

The [P99 Game Mechanics page](https://wiki.project1999.com/Game_Mechanics) and [community parses of independent hand timing](https://project1999.com/forums/showthread.php?nojs=1&page=3&t=392111) distinguish weapon rounds from individual hits: secondary attacks use their own timer and may fail their dual-wield roll; multiple main-hand hits may belong to one attack round. The raw log does not tag a hit as main-hand versus secondary, and its printed timestamp has only whole-second precision. Multiple attacks sometimes arrive in one write. The game clock is not exposed by the log, so an overlay cannot guarantee millisecond-accurate phase even if its animation runs at 60 FPS.

Use only the local character's typed melee hits and attempts (including block, dodge, parry, riposte-by-target and misses), regardless of damage amount. The existing `LogEvent::Damage` and `LogEvent::CombatAttempt` types in `src-tauri/src/domain/log_events.rs` already carry actor, target and attack kind. Do not infer a round from non-melee damage, direct casts, item clicks, procs, DoTs, bows, kicks, bashes, backstabs, disarms, other combatants or pets. Distinguish **you attempted a hit but the target riposted** (candidate normal round) from an **extra counterattack caused by you riposting** (do not treat as a new scheduled round). Where the log cannot separate a counterattack, treat it as ambiguous evidence.

### Anchor and phase estimator

1. First trustworthy main-hand attempt anchors the expected cycle. If the player only has a two-handed weapon or an unambiguous main-hand attack verb, mark it as a high-quality anchor. The weapon/delay and hand classification come from the equipment resolver, not hit damage guesses.
2. Use a monotonic local receipt clock for rendering. Capture receipt at a small live read-batch boundary, before SQLite processing. Retain the parsed EQ timestamp/source identity/offset for evidence. Several records in one write have indistinguishable receipt timing; never manufacture per-record fractional timestamps. Process only fresh live events; historical catch-up, rotation replay and delayed buffered logs must not start the animation as if they happened now. Receipt timestamps are upper bounds on event time and include logging/transport delay.
3. Group plausible same-round hits without assuming all events in one integer second are a round. A short expected-period-dependent coincidence tolerance, original record ordering, and bounded phase hypotheses separate double/triple attacks from adjacent rounds when possible. Do not refresh the countdown on every damage event. When both hands use indistinguishable attack verbs, show a low-confidence estimate and fit candidate rounds to the expected main-hand periodicity over a short bounded sample; do not claim exact hand identification or infer an offhand schedule. Never use damage bonus alone to identify the hand. If no consistent phase exists, wait for the next reliable anchor/manual resync rather than snapping to every hit.
4. Project `next_due = anchor + n × period`. Apply bounded phase corrections from later trustworthy anchors, with a tighter correction when the receipt is fresh and a wider uncertainty when logs arrive together. Display predicted-ready if no confirming event arrives; do not create combat records. If the timer is not continuously engaged, stop extrapolating after a small number of missing rounds. Tune tolerances using replay fixtures, not hard-coded assumptions about a specific weapon.
5. On character/source switch, out-of-combat/disengagement, zoning, death, clock discontinuity, long silence, backlog, or changed equipment/haste, clear the current phase or mark it syncing. Mark casting/interruption, range failure, attack-off/on observations (only when supported by actual log samples) as context/uncertainty; do not invent an exact freeze/reset rule. The [historical EQ patch notes](https://wiki.project1999.com/Patch_Notes) mention changes to hybrid-caster melee resets, but this is not evidence of the behavior for every class and P99 era; test a ranger/SK/paladin casting between rounds before treating it as confirmed.

## 4. Getting delay and haste without polling the database

The app already has `character_weapon_loadouts` (primary/secondary captured names and canonical item IDs), character level/race/class profiles, inventory output imports, item delay/haste in the wardrobe catalog, and gear-summary logic in `src/app/dps-calculator/equipment.ts`. Reuse these sources and their identity rules. In particular, worn haste is the maximum applicable worn effect across all equipped items, not only the equipped weapons.

- Load a compact current-character equipment context once on activation and upon committed character/profile/inventory/gear changes. Resolve canonical ID first; ambiguous/missing item stats stay unknown until the user selects an override. Never silently treat an old exported snapshot as current. Persist only the user's configuration/override and evidence age, not every countdown value or swing.
- **Phase 1:** auto-load known main-hand delay, worn haste and level, support manual spell/v2/total haste inputs. Show source and cap. A manual total is authoritative for the display until reset; if level is unknown, avoid false cap precision. Preserve per-character overrides and do not carry them across characters.
- **Phase 2:** optional automatic self-buff detection. Extend the existing spell catalog with a normalized, versioned read-only haste-effect projection (category, percentage or range, applicable level/duration rules, self-landing and fade evidence). Review representative spell rows for Haste, Alacrity, Celerity, Augmentation, Visions of Grandeur, Celestial Tranquility and v2 Ervaj songs. The [P99 Haste Guide](https://wiki.project1999.com/Haste_Guide) is the reference for category stacking, but spell-specific magnitudes and durations require verified entries. `spell-info.db` already stores cast-on-you, wears-off, duration and effects fields; inspect coverage before deciding whether a new reference migration is needed.
- Match only local-player buff application and fade messages in the existing shared parser. Multiple haste spells may share landing text; a self cast can provide identity when available, whereas external caster logs usually cannot distinguish spell strength or casting level. Never choose the strongest candidate silently. Maintain bounded active effects with known/probable/unknown state, expiry only when reliably established, and a manual override path. Reset uncertain buff state on startup or character switch; don't assume buffs are absent or unchanged merely because no fade line was seen. Item click haste, slow and disciplines require separate reviewed treatment. No automatic buff duration inference is needed for the MVP.

## 5. Strict architecture and performance constraints

Use a dedicated `application/swing_timer.rs` state service and `app/swing-timer/` feature module (proposed paths). The domain parser remains the single owner of normalized log events. The current ingestion coordinator forwards a tiny bounded live-evidence projection from the already parsed batch; no second tailer, no repeated regex scan, no DB read per hit, no history scan, no per-frame IPC, no hot-path synchronous network request. Cheap disabled-state and active-character filters must run before any timer computation. If the observer is behind or replaying, set stale state and re-anchor only on fresh data.

The swing clock is explicitly non-authoritative UI telemetry: use fresh receipt information independently of slower database commits, but do not change encounter damage/attribution or durable cursor behavior. The service processes a small bounded set of candidate attempts from the live batch only. If a transaction fails or a batch is replayed, drop duplicate visual evidence by source generation/offset or invalidate/re-sync the projection; never count synthetic swings. Keep equipment and settings reads on existing committed paths. Summaries are coalesced and sent only on evidence/period/state changes, not at animation speed. The window interpolates locally from the received monotonic-relative snapshot with `requestAnimationFrame`/CSS transforms, pauses when hidden or idle; one final notification can update the anchor after a burst. Do not put this clock into `global_status_snapshot` or make unrelated pages refresh.

Proposed typed snapshot: character identity, weapon item ID/name, weapon delay, level, worn/v1/v2/override haste source and effective percentage, period milliseconds, predicted remaining duration, last qualifying observation/source offset, state/confidence and revision. Carry relative time and revision across IPC because Rust's monotonic instant is process-local and the WebView's clock origin is different. Offset transport delay conservatively, and ignore stale/out-of-order snapshots. Keep settings in per-character app settings/normalized preference storage as appropriate; do not add a swing-event DB table or migration just to animate one bar. Rollback is simply disabling/removing the opt-in timer. Create a named Git checkpoint before modifying the coordinator or shared combat mechanics.

The [published P99 Play Nice Policy](https://project1999.com/forums/showthread.php?p=2908813) permits log-reading tools while prohibiting client interaction or automation. This proposed timer uses local logs, existing user-exported gear data and manually entered settings only; no client memory, packet interception, injection, game-window inspection, macros or keystroke automation. Treat the server's current rules as authoritative and reconfirm before distribution if the interaction model changes.

## 6. Validation and implementation sequence

1. Build an offline timing model and deterministic replay fixture harness with no database writes. Verify haste caps at every boundary, fractional periods, worn/v1/v2 stacking, stale/no equipment, manual overrides, precision, idle and reset. Test realistic same-second hits/misses, double attacks, delayed batches, missed secondary swings, ambiguous dual-wield evidence, special attacks, counterattacks and spell-casting interruptions.
2. Implement the opt-in floating bar using the existing undocked window pattern; feed it replay events before subscribing to live data. Verify hidden window/paused state stops render and event work, resizing, themes, keyboard accessibility, and reduced motion.
3. Connect the bounded typed live evidence path. Validate source rollover, transaction failure, restart, character change, backlog catch-up and gear/haste changes; live timing must remain independent of history scans. Maintain the training/replay mode for diagnosis and confidence tuning.
4. Compare old/new with the existing 200-fighter, 600,000-hit burst fixture: no additional event writes, no backlog or damage-total differences, no material regression in append-to-chart freshness, bounded timing state and no unnecessary full-fight snapshots. Test alongside both the compact DPS popout and main combat page. Use the System timing diagnostics (with an optional focused swing metric) to measure actual overlay event-to-frame latency and CPU during a raid.
5. Validate phase and period against a few controlled live sequences before making high-confidence claims for dual-wield. Get single-weapon samples unbuffed, with known worn haste, with a known spell haste, and a dual-wield case with different/same attack verbs; include short sessions with misses, attack toggling and casts. Use exported equipment and marked haste values for ground truth. Because logs have second resolution, evaluate calibration over several rounds and use visual observation only as independent player-provided validation, not automatic client inspection. Follow the repository's full validation/build rules before shipping.
6. Add automatic buff evidence only after the base timer is stable; use separate fixtures and feature gate so it cannot compromise the measured core parser improvement. Uncertain effects remain editable, and unsupported exceptional mechanics remain manual.

No change to the live damage chart calculations or recording policy is proposed by this plan. The ranger direct-cast attribution issue is a separate work item.
