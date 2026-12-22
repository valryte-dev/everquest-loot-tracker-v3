# Spell damage tracking: current implemented logic

This describes what V3 does today. It is an audit reference, not a claim that every rule is correct. **Audit flag** marks behavior likely worth reviewing.

## Processing pipeline

Spell damage combines:

1. EverQuest events parsed in `domain/log_events.rs`.
2. Project 1999 metadata cached separately in `spell-info.db` by `infrastructure/spell_catalog.rs`.
3. Stateful attribution and inference in `application/dot_tracking.rs`.
4. Canonical damage writes and spell summaries in `application/runtime.rs` and `application/combat_metrics.rs`.

For every complete timestamped line, the ordinary event is persisted first. The spell tracker then consumes the same parsed event, resolves prior clues, flushes inferred ticks due at that timestamp, and evaluates spell landing text.

## Catalog classification

The wiki import retains spell name, effects, duration, casting time, `Cast on You`, `Cast on Other`, and `Wears Off`.

Names are normalized by removing leading `Spell:`, converting backticks and known malformed apostrophe encodings to `'`, removing a trailing period, and trimming whitespace.

| `damage_kind` | Current rule |
| --- | --- |
| `dot` | An effect contains `Decrease Hitpoints ... by N ... per tick`, with no separate direct effect. |
| `direct` | An effect contains `Decrease Hitpoints ... by N` without `per tick`, with no DoT effect. |
| `hybrid` | Both forms were parsed. |
| `non_damage` | Neither supported form was parsed. |

Numeric rules:

- Only positive integer damage is parsed.
- A supported `X (...) to Y` expression captures `Y`.
- Duration must contain literal `N tick` or `N ticks` text.
- Tick interval is always six seconds.
- Total DoT estimate is damage per tick multiplied by tick count.

Only `direct`, `dot`, and `hybrid` entries with non-empty `Cast on Other` and usable damage data become combat profiles.

**Audit flags:** formula-based, level-scaled, negative, or unusually worded effects can fail classification; non-literal durations produce no inferred DoT; only the first supported direct and per-tick effects are used.

## Recognized spell log events

### Local cast

```text
You begin casting <Spell Name>.
```

This exact, case-sensitive shape creates one pending local cast. A new cast replaces the prior pending cast.

### Local interruption

```text
Your spell is interrupted.
```

This exact, case-sensitive shape clears both pending local-cast and item-glow clues. It creates no damage.

### Local resist

```text
Your target resisted the <Spell Name> spell.
<Target> resisted your <Spell Name> spell.
```

A resist clears the pending cast only if spell name and expected resolution time match. The parsed target is not used by the current attribution state machine.

### Item glow

```text
<Item> begins to glow.
Your <Item> begins to glow.
<SingleTokenOwner>'s <Item> begins to glow.
```

`Your` and ownerless glows parse as the active character. Named owners are limited to a single token, but only a glow owned by the active character is eligible for spell attribution. A glow is only a clue and never creates damage by itself.

### Explicit outgoing damage

```text
<Target> was hit by non-melee for N points of damage.
<Target> has taken N damage from your <Spell Name>.
```

A named `has taken ... from your <Spell>` line is canonical active-character damage and retains its spell name. A generic non-melee line immediately before a unique catalog landing is retained in tracker memory as active-character proc evidence; after the next same-target combat action confirms the proc, its logged amount becomes the proc damage. For a matching active-character direct cast of a direct/hybrid damage profile, a consecutive generic non-melee line immediately before the same-target, same-second landing is also recovered as explicit spell damage. The original source offset and raw damage line are retained. Separately, a generic non-melee line after a confirmed direct-cast or item-click landing during the previous six seconds is persisted under that spell name; the landing must precede the damage in source-file order. Other unattributed generic lines are discarded.

**Audit flag:** the six-second direct-cast/item-click association window can select the wrong spell if the active character lands multiple effects on the same target close together. A confirmed proc or a confirmed direct-cast landing can supersede a previously credited generic hit at the exact preceding byte offset, after checking the encounter/target, caster, amount and timestamp. The original damage event is reclassified rather than counted twice; direct cast recovery never steals a linked proc and never uses the catalog damage value. The three-line proc rule requires consecutive parsed log entries and the same normalized target. The two-line direct-cast rule does not depend on a following melee attack. A resist or interruption creates no damage. The ranger fixture includes Call of Flame (206), Calefaction (450), an unrelated 8-point hit on a different mob, a partial resist, a full resist, interruption, a landing without a damage line, and the legacy damage-after-landing order. No historical fight is rewritten automatically.

December 22 validation: the original ranger sequence produced exactly 656 explicit outgoing spell damage (two direct hits, zero procs) with the original line text and source offsets. The extended fixture verified the logged partial-resist amount, zero inferred damage on resist/interruption/no damage line, reverse ordering, rejection of a malformed intervening physical record, and parity of cached/SQL chart totals. All 325 Rust and 233 frontend tests, formatting, strict Clippy, and production TypeScript passed. No schema change is required. Two 600,000-hit raid benchmarks passed exact damage/cursor/chart oracles with zero final backlog. While the previous installed tracker was running, drain times were 30.61 and 30.99 seconds, cached meter/momentum/global read p95 was 23–29 ms, and append-to-chart p95 varied from 728–1,188 ms (compared with 308–531 ms in the prior verified run). These are not an isolated matched host-load comparison; the all-melee fixture does not enter the new direct-cast recovery path. Do not describe them as proof of unchanged end-to-end latency. The direct-cast rule performs extra work only on matching local-cast evidence, not on every melee hit.

Matched follow-up with the tracker closed and the same EQ process running: the exact published `v3.25.0` control (`104b163`) drained in 31.23 seconds, with meter/momentum/global query p95 of 24.87/23.99/27.29 ms and append-to-chart p95 of 1,365/1,365/1,486 ms. The corrected source drained in 30.41 seconds, with query p95 24.36/23.58/26.85 ms and append-to-chart p95 563/561/735 ms. Both retained all 600,000 hits, 200 fighters, 31.8 million active-fight damage, all 600 append markers, and no final backlog. This pair finds no evidence of an all-melee raid regression; it does not establish a general speedup or isolate the cost of recovering actual local nukes. Actual spell-specific work remains bounded to adjacent confirmed local-cast evidence only.

Direct spell rankings: the full live meter, undocked live fight summary, encounter report and training replay expose a separate ranked direct-spell card grouped by caster and spell. The card reports logged hit count, average hit and aggregate damage; hit count is not an attempted-cast count. It excludes synthetic DoT/weapon proc events and any original logged event linked to a proc. Legacy unclassified explicit damage remains visible under its original attack name. The live breakdown uses the same encounter-scoped indexed candidate read that already supplied direct-spell totals to fighter bars; aggregate per-caster totals are derived from the grouped result. In a paired spell-heavy fixture with 24,000 explicit hits, the additional name grouping increased median query time from 8.47 to 16.47 ms. The production client therefore requests the spell projection only when the encounter's spell evidence changes (damage, proc/DoT totals, caster/target, or recognized landing revision), on a coalesced 500 ms minimum cadence, and omits both spell result sets from the frequent melee timeline requests. No new writer work, global snapshot query, continuous polling loop, or retention policy is introduced. Recorded fight and replay cards aggregate their already loaded explicit damage events, with replay totals limited to the revealed events. The ultra-compact popout remains unchanged.

Validation of rankings: 325 Rust and 236 frontend tests passed, including exact per-spell and per-caster aggregation, linked-proc exclusion, cached/SQL parity, the standalone spell projection, a chart-only request with no spell rows, and unchanged revision on melee-only updates. Formatting, strict Clippy and production TypeScript passed. The 600,000-hit / 200-fighter burst used the new chart-only meter path and passed exact totals, all append markers and zero final backlog; drain 30.93 s, meter/momentum/global query p95 24.40/23.20/26.65 ms. End-to-end append p95 varied with host load (1,061/1,061/1,188 ms), within the range of the same-day comparison above. No primary database changes were made during validation.

### Explicit incoming damage

```text
You have taken N damage from <Spell Name> by <Attacker>.
```

This becomes incoming damage against the active character. There is no equivalent current pattern for spell damage against another player or pet.

## Landing recognition

Each combat profile's wiki `Cast on Other` is converted to a regex:

1. Escape the whole message.
2. Replace literal `Someone` case-insensitively with a non-greedy target capture.
3. Anchor the expression to the whole log body and match case-insensitively.

```text
Wiki: Someone staggers as the light of dawn washes over it.
Log:  Hexbone skeleton staggers as the light of dawn washes over it.
```

The target becomes `Hexbone skeleton`. A landing is accepted only if exactly one combat profile matches. Profiles reload at most once every 30 seconds per tracker instance.

**Audit flags:** messages lacking literal `Someone` are excluded; punctuation or wording differences fail; identical landing text on multiple spells is treated as ambiguous and all matches are ignored.

## Caster/source priority

For one recognized landing, priority is:

1. Recent item glow.
2. Matching local direct cast.
3. Kept memory-only while eligible for one-line local-proc confirmation, with immediately preceding generic non-melee evidence retained when present.

### Item click

A glow qualifies zero through three whole seconds after it. No database relationship between the glowing item and matched spell is required.

- caster: active character only
- attribution: `item_glow`
- activity source: `item_click`
- source name: glowing item
- proc count: no

**Audit flag:** any combat landing inside the glow window can be assigned to that item, even if item and spell are unrelated.

### Direct cast

Spell names must match ignoring case. With catalog cast time:

```text
expected landing = cast timestamp + casting time
```

The landing must be within plus or minus two seconds. Without catalog cast time, it may land zero through 15 whole seconds after cast start.

- caster: active character
- attribution: `direct_cast`
- activity source: `direct`
- proc count: no

### Unattributed observed item clicks

Some item effects do not emit another player's `begins to glow` line. The spell catalog therefore has a small, extensible `spell_source_rules` table for effects known to be item-click-only. A matching landing is written immediately to `combat_spell_activity` with:

- caster: `Unattributed`
- activity source: `unknown`
- source name: the known item when available
- proc count: no
- inferred damage: no

This keeps the landing visible in the live fight without assigning it to the next attacker or corrupting damage totals. The initial rule maps `Curse of the Spirits` (`Someone is consumed by the raging spirits of the land.`) to a possible `Spear of Fate` item click.

### Local proc

Without a qualifying active-character glow, direct cast, or cataloged item-click-only rule, the landing is not written to the database. It remains memory-only for exactly the next parsed line. The tracker also remembers whether the immediately preceding line was generic non-melee damage against the same target. The next line confirms a proc when it is a same-target:

- failed same-target combat attempt ending in `miss!`, `misses!`, `ripostes!`, `blocks!`, `parries!`, or `dodges!`;
- local melee damage event; or
- observed melee damage event whose attacker is the active character represented by `You`.

Caster selection is intentionally limited to the active character. A following melee attack alone never confirms ownership. The damage-based rule requires a known item-to-proc mapping or explicit proc-only spell rule, an immediately preceding same-target, same-second generic non-melee damage line, and the immediately following local attack within one second of the landing. For an explicit proc-only effect, an exact catalog-to-logged damage match can also confirm the local proc when another player's attack immediately follows. Direct proc damage is always the logged amount; the catalog maximum is never substituted. Ambiguous landing names may use a recent equipped-weapon match or remain unidentified, but still require logged damage.

Pure DoT proc landings cannot provide a non-melee damage line. These require a unique matching weapon in a snapshot captured at or before the landing and no more than 15 minutes old, an instant zero-mana effect with no listed castable classes or acquisition method, and the next same-target local attack. This is a conservative inference, not proof that the player has not swapped weapons. A stale snapshot, a later inventory export, an unrelated equipped item or a globally unique catalog mapping cannot establish ownership. Recognized candidates rejected at a local attack remain visible as `Unattributed` spell activity with zero proc count and zero inferred damage. Observed-player attribution remains paused.

The December 22 Smaash log is a regression fixture: Hungry Earth (26), Torbas Acid Blast (220), and an ambiguous `staggers` landing immediately followed by local melee attacks previously produced false procs. Hungry Earth is a castable Necromancer spell as well as a Gravebinder proc; neither Torbas Acid Blast nor Wrath of Nature has a weapon-proc mapping in the local catalog. A unique catalog source is not a captured weapon. The fixture now records these landings and an unsupported Dawncall landing without claiming their damage. The stricter rule applies to subsequent ingestion and replay; stored encounters are not rewritten automatically.

Validation: all 326 Rust and 236 frontend tests, formatting, strict Clippy and the production frontend build passed. The regression preserves the fixture's 104 points of ordinary melee damage and rejects all four unsupported spell landings (plus the stale-weapon DoT case). The 200-fighter, 600,000-hit raid fixture with 100,000 historical encounters and competing historical writes retained exact 31.8 million damage and zero final backlog. Drain was 30.77 s; meter/momentum/global query p95 was 25.20/24.23/28.43 ms and append-to-chart p95 was 865/864/1,045 ms. These all-melee results are comparable to the previously published run and do not isolate spell-heavy ingestion overhead. Equipment and spell-name lookups occur only for candidate landings, not every melee event. No schema migration or automatic backfill is needed; the v3.25.1 tag remains the rollback point.

**Audit flags:** inserted log chatter can make valid local procs fail; only one pending proc exists across simultaneous fights; an item-click-only spell needs a catalog source rule to remain visible without corrupting totals; no rule proves which equipped weapon caused the proc.

Observed-player inference is paused. For example, this sequence creates no proc occurrence or inferred damage because the confirming attacker is not the active character:

```text
[Mon Sep 07 08:55:39 2026] Lizzyflop says 'Ahhh, I feel much better now\...'
[Mon Sep 07 08:55:39 2026] Grink staggers.
[Mon Sep 07 08:55:39 2026] Lizzyflop crushes Grink for 30 points of damage.
```

The 30-point crush remains ordinary observed melee damage. `Grink staggers.` is not used to infer Essence Tap damage or a proc for Lizzyflop.

The same rule applies to observed-player DoT candidates:

```text
[Sun Sep 06 20:46:11 2026] Drusella Sathir staggers as the light of dawn washes over it.
[Sun Sep 06 20:46:11 2026] Balbazak pierces Drusella Sathir for 271 points of damage.
```

The 271-point pierce remains ordinary observed melee damage. Dawncall is not stored as a DoT application and no calculated ticks accrue to Balbazak.

## Direct damage accounting

Explicit damage enters `damage_events` and updates encounter totals, spell damage, hit count, max hit, participant summaries, and DPS.

An evidence-confirmed direct proc uses the immediately preceding logged non-melee amount. If the original non-melee event was already stored for the same fight, caster, timestamp and amount, the parser reclassifies that event and links it to the proc occurrence. Otherwise it creates one event for the observed amount, retaining the proc's source offsets:

```text
source_file = proc://<occurrence id>
source_offset = 1
attack_kind = <Spell Name>
damage_type = spell
attacker = confirmed caster
```

The confirming melee hit remains separate. Pure direct casts and item clicks do not infer catalog direct damage; current logic expects their explicit damage line.

**Audit flags:** duplicate suppression recognizes an explicit attack name equal to a known spell. Direct and hybrid direct proc damage is never inferred from the catalog; missing direct proc damage lines remain uncounted.

## DoT accounting

A matched profile with damage per tick and tick count creates an application after attribution by active-character direct cast, active-character item click, or an active-character attack-confirmed proc. Observed-player attacks do not create applications or inferred ticks. Unconfirmed landings create no application or inferred ticks.

Before insertion, every active same-encounter, same-target, same-spell application is marked `refreshed`, regardless of caster. The replacement resets duration:

```text
expires_at = landed_at + tick interval * total ticks
```

Tick behavior:

- Tick 1 occurs one interval after landing.
- Due count is floor of elapsed time divided by interval, clamped to total ticks.
- Each due tick becomes `dot://<application id>` with tick number as source offset.
- Ticks update ordinary encounter and participant totals.
- Final tick changes status to `expired`.
- Live mode uses local current time; historical scans advance with later log timestamps.

When explicit outgoing damage names a known spell, the newest active same-source/target/spell application has future inference disabled.

**Audit flags:** already-inferred ticks are not removed when explicit damage later appears; generic non-melee cannot disable a named DoT; fixed catalog values ignore scaling/modifiers/resists; duplicate reprocessing can mark the existing application refreshed before its replacement insert is ignored.

## Encounter association

A confirmed landing reuses an `active` encounter matching source file, log character, and target. Otherwise it creates one. Unconfirmed landings do not create encounters. Applications finish through expiration, matching mob death, active-character death, or refresh.

**Audit flags:** landing lookup does not apply the normal 120-second encounter-gap rule; one tracker holds only one cast/glow/proc clue across all fights; rescans create a tracker per file so clues cannot cross a rotated file boundary; same-name simultaneous mobs cannot be distinguished.

## Persistence

| Table | Purpose |d
| --- | --- |
| `damage_events` | Canonical explicit and inferred outgoing damage. |
| `damage_encounters` | Fight totals and lifecycle. |
| `dot_applications` | Landing attribution, tick schedule, refresh, and inference state. |
| `proc_occurrences` | Confirmed proc and inferred direct-damage identity. |
| `damage_spell_summaries` | Incremental per-encounter/caster/spell metrics. |
| `combat_spell_activity` | Recognized landing feed with source classification. |

Idempotency uses original source/offset for landings and procs, the linked original damage event or `proc://<id>` for direct proc damage, and `dot://<application id>` plus tick number for DoT ticks.

## Displayed metrics

The app exposes proc count, inferred direct proc damage, inferred DoT damage/tick count, proc-attributed DoT damage, and total proc damage. Activity views show at most the newest 24 landings per encounter. Live, docked/detached, saved detail, and training replay share fighter bars.

Fighter DPS uses each fighter's own active time, beginning with the first parsed attack attempt (including a miss, block, dodge, parry, or riposte) and ending with the encounter's current or final damage time. Older stored fights that predate attempt tracking fall back to the first landed hit. The fighter bars also show `12S DPS`, calculated as damage during the trailing 12 seconds divided by 12, matching EqTool's live-DPS convention. The rolling chart remains a separate 30-second trend.

Parsed log damage above 1,000,000 is rejected before persistence as malformed or spoofed input. This protects encounter totals and DPS calculations without affecting plausible Project 1999 combat values. Existing historical records are not rewritten automatically.

A last-known weapon snapshot is only a stale-capable candidate; it is not proof of proc source.

## Current decision flow

```text
Complete timestamped line
  +-- ordinary parser -> persist explicit outgoing/incoming damage
  +-- spell tracker
       +-- consume prior one-line proc candidate
       |    +-- same-target melee/riposte + corroborating evidence -> confirm
       |    +-- otherwise -> discard
       +-- named explicit spell damage -> disable future DoT inference
       +-- flush inferred ticks due at this timestamp
       +-- update glow/cast/interruption/resist state
       +-- exactly one Cast-on-Other profile matches?
            +-- glow <= 3s -> item click
            +-- else matching cast time -> direct
            +-- else -> keep memory-only and wait one line for proc evidence
            +-- known proc + preceding generic non-melee + confirmation -> active-character proc, logged damage
            +-- instant pure DoT + fresh matching weapon + local attack -> inferred DoT proc
            +-- otherwise `You` confirmation -> unattributed activity, no proc or damage
            +-- otherwise observed-player confirmation -> discard
            +-- confirmed attribution -> persist activity/application/encounter
```

## Correction worksheet

For each wrong result, provide the smallest contiguous excerpt containing the cast/glow, landing or resist, explicit damage, immediately following attack/riposte, and encounter ending when relevant.

| Field | Expected answer |
| --- | --- |
| Spell | Which catalog spell landed? |
| Target | Which mob received it? |
| Caster | Who gets credit? |
| Source | Direct cast, item click, active proc, observed proc, or discard? |
| Direct damage | Logged, inferred, or zero? |
| DoT damage | Amount per tick and expected ticks? |
| Proc count | Should it increment? |
| Refresh | Stack, reset, ignore, resist, or interrupt? |
| Encounter | Which fight owns it? |

Each correction should become a focused production-parser/state-machine test before behavior changes.
