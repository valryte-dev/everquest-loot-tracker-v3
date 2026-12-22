use chrono::NaiveDateTime;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

use super::merchant::MerchantAction;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QuakePhase {
    Warning,
    Start,
}

impl QuakePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Start => "start",
        }
    }
}

fn quake_phase(body: &str) -> Option<QuakePhase> {
    let body = body.trim_end_matches(['.', '!']);
    if body.eq_ignore_ascii_case("The gods have awoken to unleash their wrath across Norrath") {
        return Some(QuakePhase::Start);
    }
    [
        "You feel you should get somewhere safe as soon as possible",
        "You feel the need to get somewhere safe quickly",
        "You feel the need to get somewhere safe, quickly",
        "You feel the need to seek shelter",
        concat!(
            "An unsettling silence smothers the land. Not a complete silence, but somehow ",
            "quieter for it, the way a thick blanket of snow muffles the noise of the world. ",
            "The chill of it pierces your bones, and you know, danger approaches"
        ),
    ]
    .iter()
    .any(|warning| body.eq_ignore_ascii_case(warning))
    .then_some(QuakePhase::Warning)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GroupChangeKind {
    Joined,
    Left,
    Spoke,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChatChannel {
    Group,
    Guild,
}

impl ChatChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Guild => "guild",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LevelChangeKind {
    Gained,
    Lost,
}

impl LevelChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gained => "gained",
            Self::Lost => "lost",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DamageType {
    Melee,
    Spell,
}

impl DamageType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Melee => "melee",
            Self::Spell => "spell",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LogEvent {
    GameTime {
        happened_at: NaiveDateTime,
        game_date: String,
        minutes_since_midnight: u16,
    },
    Loot {
        happened_at: NaiveDateTime,
        looter: String,
        item_name: String,
    },
    LevelChanged {
        happened_at: NaiveDateTime,
        level: u16,
        direction: LevelChangeKind,
    },
    ExperienceGained {
        happened_at: NaiveDateTime,
    },
    ZoneChanged {
        happened_at: NaiveDateTime,
        zone_name: String,
        evidence: String,
    },
    PlayerLocation {
        happened_at: NaiveDateTime,
        north_south_milli: i64,
        east_west_milli: i64,
        elevation_milli: i64,
    },

    PlayerDeath {
        happened_at: NaiveDateTime,
        killer_name: String,
    },
    Damage {
        happened_at: NaiveDateTime,
        attacker_name: String,
        mob_name: String,
        attack: String,
        amount: u64,
        damage_type: DamageType,
    },
    ObservedMelee {
        happened_at: NaiveDateTime,
        subject_name: String,
        target_name: String,
        attack: String,
        amount: u64,
    },
    IncomingDamage {
        happened_at: NaiveDateTime,
        attacker_name: String,
        target_name: String,
        attack: String,
        amount: u64,
    },
    MobSlain {
        happened_at: NaiveDateTime,
        mob_name: String,
        killer: Option<String>,
    },
    SpawnTimerTrigger {
        happened_at: NaiveDateTime,
        mob_name: String,
        trigger_kind: String,
    },
    Quake {
        happened_at: NaiveDateTime,
        phase: QuakePhase,
    },
    GroupChange {
        happened_at: NaiveDateTime,
        character: String,
        change: GroupChangeKind,
    },
    GroupCleared {
        happened_at: NaiveDateTime,
    },
    ItemGlow {
        happened_at: NaiveDateTime,
        owner_name: Option<String>,
        item_name: String,
    },
    SpellCastStarted {
        happened_at: NaiveDateTime,
        spell_name: String,
    },
    SpellInterrupted {
        happened_at: NaiveDateTime,
    },
    SpellResisted {
        happened_at: NaiveDateTime,
        spell_name: String,
        target_name: Option<String>,
    },
    CombatAttempt {
        happened_at: NaiveDateTime,
        attacker_name: String,
        mob_name: String,
        attack: String,
    },
    MerchantListing {
        happened_at: NaiveDateTime,
        speaker: String,
        action: MerchantAction,
        message: String,
    },
    DirectTell {
        happened_at: NaiveDateTime,
        speaker: String,
        message: String,
    },
    PetAttack {
        happened_at: NaiveDateTime,
        pet_name: String,
        target_name: String,
    },
    TradeOffer {
        happened_at: NaiveDateTime,
        offerer: String,
        message: String,
        item_names: Vec<String>,
    },
    LinkedItems {
        happened_at: NaiveDateTime,
        speaker: String,
        channel: ChatChannel,
        message: String,
        item_names: Vec<String>,
    },
    ClericHealCall {
        happened_at: NaiveDateTime,
        cleric_name: String,
        call_number: u32,
        target_name: Option<String>,
        channel: ChatChannel,
        message: String,
    },
    GuildSlowCall {
        happened_at: NaiveDateTime,
        speaker_name: String,
        mob_name: String,
        message: String,
    },
}

/// P99 combat values are many orders of magnitude below this ceiling. Rejecting
/// larger values prevents malformed or spoofed log lines from overflowing fight
/// totals while leaving ample room for future legitimate content.
pub const MAX_PLAUSIBLE_DAMAGE: u64 = 1_000_000;

fn parse_damage_amount(value: &str) -> Option<u64> {
    let amount = value.parse::<u64>().ok()?;
    (amount <= MAX_PLAUSIBLE_DAMAGE).then_some(amount)
}

fn loot() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(
            r"^--(?<who>You|[A-Za-z][A-Za-z'_-]*) (?:have|has) looted (?:an? )?(?<item>.+?)\.--$",
        )
        .expect("valid loot regex")
    })
}

fn gained_level() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You have gained a level! Welcome to level (?<level>\d+)!$")
            .expect("valid gained level regex")
    })
}

fn lost_level() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You have lost a level! You are now level (?<level>\d+)!$")
            .expect("valid lost level regex")
    })
}

fn experience_gained() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"(?i)^You gain (?:party )?experience!+$")
            .expect("valid experience gained regex")
    })
}

fn game_time() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(
            r"(?i)^Game Time:\s*(?<date>.+?)\s*-\s*(?<hour>\d{1,2})(?::(?<minute>\d{2}))?\s*(?<period>AM|PM)\s*$",
        )
        .expect("valid game time regex")
    })
}

fn entered_zone() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"(?i)^You have entered (?<zone>.+?)\.?$").expect("valid entered zone regex")
    })
}

fn who_zone() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"(?i)^(?:Players in|There (?:is|are) \d+ players? in) (?<zone>.+?):?\.?$")
            .expect("valid who zone regex")
    })
}

fn local_kill() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You have slain (?<mob>.+)!$").expect("valid local kill regex")
    })
}

fn remote_kill() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?<mob>.+) has been slain by (?<killer>.+)!$")
            .expect("valid remote kill regex")
    })
}

fn angry_goblin_timer_trigger() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"(?i)^an angry goblin howls in triumph!$")
            .expect("valid angry goblin timer trigger regex")
    })
}

fn joined() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?<name>[A-Za-z][A-Za-z'_-]*) has joined the group\.$")
            .expect("valid join regex")
    })
}

fn local_joined() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You have joined the group\.$").expect("valid local join regex")
    })
}

fn left() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?<name>[A-Za-z][A-Za-z'_-]*) has left the group\.$")
            .expect("valid leave regex")
    })
}

fn group_tell() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?<name>You|[A-Za-z][A-Za-z'_-]*) tell(?:s)? the group, .+$")
            .expect("valid group tell regex")
    })
}

fn linked_chat() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(
            r"^(?<name>You|[A-Za-z][A-Za-z'_-]*) tell(?:s)? the (?<channel>group|guild),\s*(?<message>.+)$",
        )
        .expect("valid linked chat regex")
    })
}

fn cleric_heal_call() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(
            r"(?i)\blof\s*[-:#]?\s*0*(?<number>\d{1,4})\s*[-:]?\s*ch\b(?:\s*[-:]\s*(?<target>[A-Za-z][A-Za-z'_-]*))?",
        )
        .expect("valid cleric heal call regex")
    })
}

fn guild_slow_prefix() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"(?i)\bslow(?:ed)?(?:\s+landed)?(?:\s+is)?(?:\s+on)?\s*[:=-]?\s+(?<mob>[A-Za-z][A-Za-z0-9' -]{1,80})")
            .expect("valid guild slow prefix regex")
    })
}

fn guild_slow_suffix() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"(?i)(?<mob>[A-Za-z][A-Za-z0-9' -]{1,80}?)\s+(?:is\s+)?slowed\b")
            .expect("valid guild slow suffix regex")
    })
}

fn guild_slow_mob(message: &str) -> Option<String> {
    let captures = guild_slow_prefix()
        .captures(message)
        .or_else(|| guild_slow_suffix().captures(message))?;
    let mob = captures.name("mob")?.as_str().trim_matches(|value: char| {
        value.is_whitespace()
            || matches!(value, '.' | '!' | '?' | ',' | ':' | ';' | '-' | '\'' | '"')
    });
    let mob = [" now", " please", " inc", " incoming"]
        .iter()
        .find_map(|suffix| {
            mob.to_ascii_lowercase()
                .strip_suffix(suffix)
                .map(|_| &mob[..mob.len() - suffix.len()])
        })
        .unwrap_or(mob)
        .trim();
    (!mob.is_empty()).then(|| mob.to_owned())
}

fn outgoing_party_chat() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You tell your party,\s*(?<message>.+)$").expect("valid outgoing party regex")
    })
}

fn outgoing_guild_chat() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You say to your guild,\s*(?<message>.+)$")
            .expect("valid outgoing guild regex")
    })
}

fn removed_from_group() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You have been removed from the group\.$").expect("valid group removal regex")
    })
}

fn auction() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?<name>You|[A-Za-z][A-Za-z'_-]*) auction(?:s)?,\s*(?<message>.+)$")
            .expect("valid auction regex")
    })
}

fn pet_attack_tell() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r#"(?i)^(?<pet>.+?) tells you,\s*['"]?Attacking (?<target>.+?) Master\.['"]?$"#)
            .expect("valid pet attack tell regex")
    })
}

fn direct_tell() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r#"^\[?(?<name>[A-Za-z][A-Za-z'_-]*)\]? tells you,\s*(?<message>.+)$"#)
            .expect("valid direct tell regex")
    })
}

fn player_death() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You have been slain by (?<killer>.+)!$").expect("valid player death regex")
    })
}

fn healing_message() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:You|[A-Za-z][A-Za-z'_-]*) (?:have|has) healed .+? for \d+(?: hit)? points?(?: of health)?[.!]?$",
        )
        .expect("valid healing message regex")
    })
}

fn spell_cast_started() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You begin casting (?<spell>.+)\.$").expect("valid spell cast regex")
    })
}
fn spell_interrupted() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^Your spell is interrupted\.$").expect("valid spell interruption regex")
    })
}
fn spell_resisted() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?:Your target resisted the (?<local_spell>.+?) spell\.|(?<target>.+?) resisted your (?<target_spell>.+?)(?: spell)?[.!])$")
            .expect("valid spell resist regex")
    })
}
fn item_glow() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?:(?<owner>Your|[A-Za-z][A-Za-z'_-]*'s)\s+)?(?<item>.+?) begins to glow\.$")
            .expect("valid item glow regex")
    })
}

fn combat_attempt() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?<attacker>You|[A-Za-z][A-Za-z'_-]*) (?:try|tries) to (?<attack>[A-Za-z-]+) (?<mob>.+?), but (?:(?:.+? )?(?:ripostes|blocks|parries|dodges)|miss(?:es)?)!$")
            .expect("valid combat attempt regex")
    })
}

fn melee_damage() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You (?<attack>hit|kick|bash|punch|slash|crush|pierce|backstab|claw|bite|maul|smash|sting|gore) (?<mob>.+?) for (?<damage>\d+) points? of damage\.$")
            .expect("valid melee damage regex")
    })
}

fn observed_melee_damage() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?<subject>.+?) (?<attack>hits|kicks|bashes|punches|slashes|crushes|pierces|backstabs|claws|bites|mauls|smashes|stings|gores) (?<target>.+?) for (?<damage>\d+) points? of damage\.$")
            .expect("valid observed melee damage regex")
    })
}

fn incoming_spell_damage() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^You have taken (?<damage>\d+) (?:points? of )?damage from (?<spell>.+?) by (?<attacker>.+?)[.!]$")
            .expect("valid incoming spell damage regex")
    })
}

fn normalized_other_attack(value: &str) -> &'static str {
    match value {
        "hits" => "hit",
        "kicks" => "kick",
        "bashes" => "bash",
        "punches" => "punch",
        "slashes" => "slash",
        "crushes" => "crush",
        "pierces" => "pierce",
        "backstabs" => "backstab",
        "claws" => "claw",
        "bites" => "bite",
        "mauls" => "maul",
        "smashes" => "smash",
        "stings" => "sting",
        "gores" => "gore",
        _ => "hit",
    }
}

fn non_melee_damage() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?<mob>.+?) was hit by non-melee for (?<damage>\d+) points? of damage\.$")
            .expect("valid non-melee damage regex")
    })
}

fn damage_over_time() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^(?<mob>.+?) has taken (?<damage>\d+) damage from your (?<spell>.+)\.$")
            .expect("valid damage over time regex")
    })
}

fn trade_offer() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"^\[?(?<name>[A-Za-z][A-Za-z'_-]*)\]? has offered you(?:\s+(?<message>.+))?$")
            .expect("valid trade offer regex")
    })
}

fn merchant_intent() -> &'static Regex {
    static VALUE: OnceLock<Regex> = OnceLock::new();
    VALUE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?<action>WTS|WTB)\b").expect("valid merchant intent regex")
    })
}

pub fn parse_envelope(line: &str) -> Option<(NaiveDateTime, &str)> {
    // EverQuest's envelope has a fixed 24-byte timestamp. Slice it directly instead of
    // running a regular expression for every line; combat bursts can contain thousands of
    // otherwise ordinary melee messages. Keep trim/whitespace behavior equivalent to the
    // previous envelope regex.
    let line = line.trim();
    let envelope = line.strip_prefix('[')?;
    let timestamp = envelope.get(..24)?;
    let remainder = envelope.get(24..)?.strip_prefix(']')?;
    let happened_at = NaiveDateTime::parse_from_str(timestamp, "%a %b %d %H:%M:%S %Y").ok()?;
    Some((happened_at, remainder.trim_start()))
}

pub fn parse_log_event(line: &str, active_character: &str) -> Option<LogEvent> {
    let (happened_at, body) = parse_envelope(line)?;
    parse_event_body(happened_at, body, active_character)
}

/// The runtime already parses the common envelope for spell tracking; reuse it
/// instead of parsing the timestamp independently for every consumer.
pub(crate) fn parse_event_body(
    happened_at: NaiveDateTime,
    body: &str,
    active_character: &str,
) -> Option<LogEvent> {
    if let Some(phase) = quake_phase(body) {
        return Some(LogEvent::Quake { happened_at, phase });
    }
    if let Some(coordinates) = body.strip_prefix("Your Location is ") {
        let values = coordinates
            .split(',')
            .map(|value| value.trim().parse::<f64>().ok())
            .collect::<Option<Vec<_>>>()?;
        if values.len() == 3
            && values
                .iter()
                .all(|value| value.is_finite() && value.abs() <= 1_000_000.0)
        {
            return Some(LogEvent::PlayerLocation {
                happened_at,
                north_south_milli: (values[0] * 1000.0).round() as i64,
                east_west_milli: (values[1] * 1000.0).round() as i64,
                elevation_milli: (values[2] * 1000.0).round() as i64,
            });
        }
        return None;
    }
    if let Some(value) = game_time().captures(body) {
        let hour = value.name("hour")?.as_str().parse::<u16>().ok()?;
        let minute = value
            .name("minute")
            .map(|part| part.as_str().parse::<u16>().ok())
            .unwrap_or(Some(0))?;
        if !(1..=12).contains(&hour) || minute > 59 {
            return None;
        }
        let period = value.name("period")?.as_str();
        let hour_24 = match (hour, period.eq_ignore_ascii_case("PM")) {
            (12, false) => 0,
            (12, true) => 12,
            (value, true) => value + 12,
            (value, false) => value,
        };
        return Some(LogEvent::GameTime {
            happened_at,
            game_date: value.name("date")?.as_str().trim().to_owned(),
            minutes_since_midnight: hour_24 * 60 + minute,
        });
    }
    for (pattern, direction) in [
        (gained_level(), LevelChangeKind::Gained),
        (lost_level(), LevelChangeKind::Lost),
    ] {
        if let Some(value) = pattern.captures(body) {
            return Some(LogEvent::LevelChanged {
                happened_at,
                level: value.name("level")?.as_str().parse().ok()?,
                direction,
            });
        }
    }
    if experience_gained().is_match(body) {
        return Some(LogEvent::ExperienceGained { happened_at });
    }
    for (pattern, evidence) in [(entered_zone(), "entered"), (who_zone(), "who")] {
        if let Some(value) = pattern.captures(body) {
            let zone_name = value.name("zone")?.as_str().trim();
            // Friends and server-wide /who output ends with "players in EverQuest". It is a
            // population summary, not a zone transition, and must not replace the last real zone.
            if evidence == "who" && zone_name.eq_ignore_ascii_case("EverQuest") {
                return None;
            }
            return Some(LogEvent::ZoneChanged {
                happened_at,
                zone_name: zone_name.to_owned(),
                evidence: evidence.to_owned(),
            });
        }
    }
    if let Some(value) = player_death().captures(body) {
        return Some(LogEvent::PlayerDeath {
            happened_at,
            killer_name: value.name("killer")?.as_str().trim().to_owned(),
        });
    }
    if healing_message().is_match(body) {
        return None;
    }
    // Match the overwhelmingly common combat forms before spell-state and chat patterns.
    // EqTool follows the same first-handler-wins strategy and explicitly puts damage first so
    // raid spam does not traverse every uncommon parser for every swing.
    if let Some(value) = combat_attempt().captures(body) {
        let attacker = value["attacker"].trim();
        return Some(LogEvent::CombatAttempt {
            happened_at,
            attacker_name: if attacker.eq_ignore_ascii_case("You") {
                active_character.to_owned()
            } else {
                attacker.to_owned()
            },
            mob_name: value["mob"].trim().to_owned(),
            attack: value["attack"].to_ascii_lowercase(),
        });
    }
    if let Some(value) = melee_damage().captures(body) {
        return Some(LogEvent::Damage {
            happened_at,
            attacker_name: active_character.to_owned(),
            mob_name: value["mob"].trim().to_owned(),
            attack: value["attack"].to_ascii_lowercase(),
            amount: parse_damage_amount(&value["damage"])?,
            damage_type: DamageType::Melee,
        });
    }
    if let Some(value) = incoming_spell_damage().captures(body) {
        return Some(LogEvent::IncomingDamage {
            happened_at,
            attacker_name: value["attacker"].trim().to_owned(),
            target_name: active_character.to_owned(),
            attack: value["spell"].trim().to_owned(),
            amount: parse_damage_amount(&value["damage"])?,
        });
    }
    if let Some(value) = observed_melee_damage().captures(body) {
        let target = value["target"].trim();
        if target.eq_ignore_ascii_case("YOU") {
            return Some(LogEvent::IncomingDamage {
                happened_at,
                attacker_name: value["subject"].trim().to_owned(),
                target_name: active_character.to_owned(),
                attack: normalized_other_attack(&value["attack"]).to_owned(),
                amount: parse_damage_amount(&value["damage"])?,
            });
        }
        return Some(LogEvent::ObservedMelee {
            happened_at,
            subject_name: value["subject"].trim().to_owned(),
            target_name: target.to_owned(),
            attack: normalized_other_attack(&value["attack"]).to_owned(),
            amount: parse_damage_amount(&value["damage"])?,
        });
    }
    if let Some(value) = spell_cast_started().captures(body) {
        return Some(LogEvent::SpellCastStarted {
            happened_at,
            spell_name: value["spell"].trim().to_owned(),
        });
    }
    if spell_interrupted().is_match(body) {
        return Some(LogEvent::SpellInterrupted { happened_at });
    }
    if let Some(value) = spell_resisted().captures(body) {
        let spell_name = value
            .name("local_spell")
            .or_else(|| value.name("target_spell"))?;
        return Some(LogEvent::SpellResisted {
            happened_at,
            spell_name: spell_name.as_str().trim().to_owned(),
            target_name: value
                .name("target")
                .map(|target| target.as_str().trim().to_owned()),
        });
    }
    if let Some(value) = item_glow().captures(body) {
        let owner = value
            .name("owner")
            .map(|owner| owner.as_str().trim_end_matches("'s"));
        return Some(LogEvent::ItemGlow {
            happened_at,
            owner_name: owner.map(|name| {
                if name.eq_ignore_ascii_case("Your") {
                    active_character.to_owned()
                } else {
                    name.to_owned()
                }
            }),
            item_name: value["item"].trim().to_owned(),
        });
    }
    if let Some(value) = non_melee_damage().captures(body) {
        return Some(LogEvent::Damage {
            happened_at,
            attacker_name: active_character.to_owned(),
            mob_name: value["mob"].trim().to_owned(),
            attack: "non-melee".to_owned(),
            amount: parse_damage_amount(&value["damage"])?,
            damage_type: DamageType::Spell,
        });
    }
    if let Some(value) = damage_over_time().captures(body) {
        return Some(LogEvent::Damage {
            happened_at,
            attacker_name: active_character.to_owned(),
            mob_name: value["mob"].trim().to_owned(),
            attack: value["spell"].trim().to_owned(),
            amount: parse_damage_amount(&value["damage"])?,
            damage_type: DamageType::Spell,
        });
    }
    if let Some(value) = loot().captures(body) {
        let who = value.name("who")?.as_str();
        return Some(LogEvent::Loot {
            happened_at,
            looter: if who.eq_ignore_ascii_case("You") {
                active_character.to_owned()
            } else {
                who.to_owned()
            },
            item_name: value.name("item")?.as_str().to_owned(),
        });
    }
    if let Some(value) = trade_offer().captures(body) {
        let message = value
            .name("message")
            .map(|value| value.as_str())
            .unwrap_or_default()
            .trim();
        let mut item_names = extract_item_links(message);
        if item_names.is_empty() {
            let plain_message = unquote(message);
            let plain_message = plain_message.trim_end_matches(['.', '!']).trim();
            let plain = plain_message
                .strip_prefix("an ")
                .or_else(|| plain_message.strip_prefix("a "))
                .unwrap_or(plain_message)
                .trim();
            if !plain.is_empty() && !plain.eq_ignore_ascii_case("nothing") {
                item_names.push(plain.to_owned());
            }
        }
        return Some(LogEvent::TradeOffer {
            happened_at,
            offerer: value["name"].to_owned(),
            message: message.to_owned(),
            item_names,
        });
    }
    if let Some(value) = auction().captures(body) {
        let message = unquote(value.name("message")?.as_str());
        if let Some(intent) = merchant_intent().captures(&message) {
            let action = if intent["action"].eq_ignore_ascii_case("WTS") {
                MerchantAction::Wts
            } else {
                MerchantAction::Wtb
            };
            let who = value.name("name")?.as_str();
            return Some(LogEvent::MerchantListing {
                happened_at,
                speaker: if who.eq_ignore_ascii_case("You") {
                    active_character.to_owned()
                } else {
                    who.to_owned()
                },
                action,
                message,
            });
        }
    }
    if let Some(value) = pet_attack_tell().captures(body) {
        return Some(LogEvent::PetAttack {
            happened_at,
            pet_name: value["pet"].trim().to_owned(),
            target_name: value["target"].trim().to_owned(),
        });
    }
    if let Some(value) = direct_tell().captures(body) {
        return Some(LogEvent::DirectTell {
            happened_at,
            speaker: value["name"].to_owned(),
            message: unquote(value.name("message")?.as_str()),
        });
    }
    for (pattern, channel) in [
        (outgoing_party_chat(), ChatChannel::Group),
        (outgoing_guild_chat(), ChatChannel::Guild),
    ] {
        if let Some(value) = pattern.captures(body) {
            let message = value.name("message")?.as_str().to_owned();
            let clean_message = unquote(&message);
            if channel == ChatChannel::Guild {
                if let Some(call) = cleric_heal_call().captures(&clean_message) {
                    return Some(LogEvent::ClericHealCall {
                        happened_at,
                        cleric_name: active_character.to_owned(),
                        call_number: call.name("number")?.as_str().parse().ok()?,
                        target_name: call.name("target").map(|value| value.as_str().to_owned()),
                        channel,
                        message: clean_message,
                    });
                }
                if let Some(mob_name) = guild_slow_mob(&clean_message) {
                    return Some(LogEvent::GuildSlowCall {
                        happened_at,
                        speaker_name: active_character.to_owned(),
                        mob_name,
                        message: clean_message,
                    });
                }
            }
            return Some(LogEvent::LinkedItems {
                happened_at,
                speaker: active_character.to_owned(),
                channel,
                item_names: extract_linked_item_names(&message),
                message,
            });
        }
    }
    if let Some(value) = linked_chat().captures(body) {
        let message = value.name("message")?.as_str().to_owned();
        let item_names = extract_linked_item_names(&message);
        let who = value.name("name")?.as_str();
        let speaker = if who.eq_ignore_ascii_case("You") {
            active_character.to_owned()
        } else {
            who.to_owned()
        };
        let channel = if value["channel"].eq_ignore_ascii_case("group") {
            ChatChannel::Group
        } else {
            ChatChannel::Guild
        };
        let clean_message = unquote(&message);
        if channel == ChatChannel::Guild {
            if let Some(call) = cleric_heal_call().captures(&clean_message) {
                return Some(LogEvent::ClericHealCall {
                    happened_at,
                    cleric_name: speaker,
                    call_number: call.name("number")?.as_str().parse().ok()?,
                    target_name: call.name("target").map(|value| value.as_str().to_owned()),
                    channel,
                    message: clean_message,
                });
            }
            if let Some(mob_name) = guild_slow_mob(&clean_message) {
                return Some(LogEvent::GuildSlowCall {
                    happened_at,
                    speaker_name: speaker,
                    mob_name,
                    message: clean_message,
                });
            }
        }
        return Some(LogEvent::LinkedItems {
            happened_at,
            speaker,
            channel,
            message,
            item_names,
        });
    }
    if let Some(value) = local_kill().captures(body) {
        return Some(LogEvent::MobSlain {
            happened_at,
            mob_name: value["mob"].to_owned(),
            killer: Some(active_character.to_owned()),
        });
    }
    if let Some(value) = remote_kill().captures(body) {
        return Some(LogEvent::MobSlain {
            happened_at,
            mob_name: value["mob"].to_owned(),
            killer: Some(value["killer"].to_owned()),
        });
    }
    if angry_goblin_timer_trigger().is_match(body) {
        return Some(LogEvent::SpawnTimerTrigger {
            happened_at,
            mob_name: "an angry goblin".to_owned(),
            trigger_kind: "triumphEmote".to_owned(),
        });
    }
    if removed_from_group().is_match(body) {
        return Some(LogEvent::GroupCleared { happened_at });
    }
    if local_joined().is_match(body) {
        return Some(LogEvent::GroupChange {
            happened_at,
            character: active_character.to_owned(),
            change: GroupChangeKind::Joined,
        });
    }
    for (pattern, change) in [
        (joined(), GroupChangeKind::Joined),
        (left(), GroupChangeKind::Left),
        (group_tell(), GroupChangeKind::Spoke),
    ] {
        if let Some(value) = pattern.captures(body) {
            let name = &value["name"];
            return Some(LogEvent::GroupChange {
                happened_at,
                character: if change == GroupChangeKind::Spoke && name.eq_ignore_ascii_case("You") {
                    active_character.to_owned()
                } else {
                    name.to_owned()
                },
                change,
            });
        }
    }
    None
}

pub fn extract_item_links(message: &str) -> Vec<String> {
    const TITANIUM_LINK_METADATA_LEN: usize = 45;
    let mut items = Vec::new();
    let mut remaining = message;
    while let Some(start) = remaining.find('\u{12}') {
        remaining = &remaining[start + 1..];
        let Some(end) = remaining.find('\u{12}') else {
            break;
        };
        let payload = &remaining[..end];
        remaining = &remaining[end + 1..];
        let bytes = payload.as_bytes();
        if bytes.len() <= TITANIUM_LINK_METADATA_LEN
            || !bytes[..TITANIUM_LINK_METADATA_LEN]
                .iter()
                .all(u8::is_ascii_hexdigit)
        {
            continue;
        }
        // Live Titanium links put the display name immediately after the
        // 45-character metadata block. Generated social links may add spaces.
        let name = payload[TITANIUM_LINK_METADATA_LEN..].trim();
        if !name.is_empty() {
            items.push(name.to_owned());
        }
    }
    items
}

fn extract_linked_item_names(message: &str) -> Vec<String> {
    let encoded = extract_item_links(message);
    if !encoded.is_empty() {
        return encoded;
    }
    extract_contextual_item_mentions(message)
}

fn extract_contextual_item_mentions(message: &str) -> Vec<String> {
    let clean = unquote(message);
    let lower = clean.to_ascii_lowercase();
    let Some(end) = [" is rotting", " rotting"]
        .iter()
        .filter_map(|marker| lower.find(marker))
        .min()
    else {
        return Vec::new();
    };
    let candidate = clean[..end]
        .trim()
        .trim_matches(|character: char| matches!(character, ':' | '-' | ',' | ';'));
    let word_count = candidate.split_whitespace().count();
    let rejected = [
        "it",
        "this",
        "that",
        "something",
        "anything",
        "corpse",
        "mob",
    ]
    .iter()
    .any(|word| candidate.eq_ignore_ascii_case(word));
    if candidate.len() < 2
        || candidate.len() > 120
        || word_count == 0
        || word_count > 15
        || rejected
    {
        Vec::new()
    } else {
        vec![candidate.to_owned()]
    }
}
fn unquote(value: &str) -> String {
    let value = value.trim();
    let paired = (value.starts_with('\'') && value.ends_with('\''))
        || (value.starts_with('"') && value.ends_with('"'));
    if paired && value.len() >= 2 {
        value[1..value.len() - 1].trim().to_owned()
    } else {
        value.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn mass_combat_spam_parser_stays_bounded() {
        const LINE_COUNT: usize = 20_000;
        let started = Instant::now();
        let parsed = (0..LINE_COUNT)
            .filter(|index| {
                let line = format!(
                    "[Sat Sep 05 10:00:00 2026] Fighter{} crushes a raid target for {} points of damage.",
                    index % 200,
                    index % 500 + 1
                );
                matches!(
                    parse_log_event(&line, "Tester"),
                    Some(LogEvent::ObservedMelee { .. })
                )
            })
            .count();
        let elapsed = started.elapsed();
        eprintln!("parsed {LINE_COUNT} mass-combat lines in {elapsed:?}");
        assert_eq!(parsed, LINE_COUNT);
        assert!(
            elapsed < Duration::from_secs(5),
            "mass-combat parsing took {elapsed:?}"
        );
    }

    #[test]
    fn parses_angry_goblin_triumph_as_a_timer_trigger_not_a_kill() {
        let event = parse_log_event(
            "[Thu Oct 29 14:10:13 2026] an angry goblin howls in triumph!",
            "Tester",
        );
        assert!(matches!(
            event,
            Some(LogEvent::SpawnTimerTrigger {
                ref mob_name,
                ref trigger_kind,
                ..
            }) if mob_name == "an angry goblin" && trigger_kind == "triumphEmote"
        ));
    }

    #[test]
    fn recognizes_quake_broadcasts_but_not_chat_quotes() {
        for (body, phase) in [
            (
                "You feel the need to get somewhere safe, quickly",
                QuakePhase::Warning,
            ),
            ("You feel the need to seek shelter!", QuakePhase::Warning),
            (
                "The gods have awoken to unleash their wrath across Norrath.",
                QuakePhase::Start,
            ),
        ] {
            let line = format!("[Tue Nov 17 14:05:58 2026] {body}");
            assert!(
                matches!(parse_log_event(&line, "Tester"), Some(LogEvent::Quake { phase: found, .. }) if found == phase)
            );
            let chat = format!("[Tue Nov 17 14:05:58 2026] Someone tells the guild, '{body}'");
            assert!(!matches!(
                parse_log_event(&chat, "Tester"),
                Some(LogEvent::Quake { .. })
            ));
        }
    }

    #[test]
    fn parses_melee_non_melee_and_damage_over_time() {
        let melee = parse_log_event(
            "[Sat Sep 05 10:00:00 2026] You slash a frost giant for 123 points of damage.",
            "Youngman",
        );
        assert!(matches!(
            melee,
            Some(LogEvent::Damage { ref mob_name, ref attack, amount: 123, damage_type: DamageType::Melee, .. })
                if mob_name == "a frost giant" && attack == "slash"
        ));

        let spell = parse_log_event(
            "[Sat Sep 05 10:00:01 2026] a frost giant was hit by non-melee for 250 points of damage.",
            "Youngman",
        );
        assert!(matches!(
            spell,
            Some(LogEvent::Damage { ref mob_name, amount: 250, damage_type: DamageType::Spell, .. })
                if mob_name == "a frost giant"
        ));

        let dot = parse_log_event(
            "[Sat Sep 05 10:00:02 2026] a frost giant has taken 42 damage from your Engulfing Darkness.",
            "Youngman",
        );
        assert!(matches!(
            dot,
            Some(LogEvent::Damage { ref attack, ref attacker_name, amount: 42, damage_type: DamageType::Spell, .. })
                if attack == "Engulfing Darkness" && attacker_name == "Youngman"
        ));

        let other = parse_log_event(
            "[Sat Sep 05 07:39:45 2026] Legiteral crushes a mortiferous golem for 81 points of damage.",
            "Youngman",
        );
        assert!(matches!(
            other,
            Some(LogEvent::ObservedMelee { ref subject_name, ref target_name, ref attack, amount: 81, .. })
                if subject_name == "Legiteral" && target_name == "a mortiferous golem" && attack == "crush"
        ));
    }

    #[test]
    fn rejects_impossible_damage_values_before_they_reach_combat_storage() {
        let impossible = parse_log_event(
            "[Sat Sep 05 10:00:00 2026] Rimurok slashes a raid target for 9999999999999999 points of damage.",
            "Youngman",
        );
        let ceiling = parse_log_event(
            "[Sat Sep 05 10:00:01 2026] You slash a raid target for 1000000 points of damage.",
            "Youngman",
        );
        assert!(impossible.is_none());
        assert!(matches!(
            ceiling,
            Some(LogEvent::Damage {
                amount: MAX_PLAUSIBLE_DAMAGE,
                ..
            })
        ));
    }

    #[test]
    fn parses_mob_damage_against_the_active_and_other_players() {
        let active = parse_log_event(
            "[Sat Sep 05 07:39:46 2026] A mortiferous golem crushes YOU for 92 points of damage.",
            "Youngman",
        );
        assert!(matches!(
            active,
            Some(LogEvent::IncomingDamage { ref attacker_name, ref target_name, ref attack, amount: 92, .. })
                if attacker_name == "A mortiferous golem" && target_name == "Youngman" && attack == "crush"
        ));

        let observed = parse_log_event(
            "[Sat Sep 05 07:39:47 2026] A mortiferous golem hits Legiteral for 74 points of damage.",
            "Youngman",
        );
        assert!(matches!(
            observed,
            Some(LogEvent::ObservedMelee { ref subject_name, ref target_name, ref attack, amount: 74, .. })
                if subject_name == "A mortiferous golem" && target_name == "Legiteral" && attack == "hit"
        ));

        let spell = parse_log_event(
            "[Sat Sep 05 07:39:48 2026] You have taken 120 damage from Ice Comet by A mortiferous golem.",
            "Youngman",
        );
        assert!(matches!(
            spell,
            Some(LogEvent::IncomingDamage { ref attacker_name, ref target_name, ref attack, amount: 120, .. })
                if attacker_name == "A mortiferous golem" && target_name == "Youngman" && attack == "Ice Comet"
        ));
    }

    #[test]
    fn healing_is_never_reported_as_damage() {
        for line in [
            "[Sat Sep 05 10:00:00 2026] You have healed Legiteral for 120 points.",
            "[Sat Sep 05 10:00:01 2026] Youngman has healed Legiteral for 95 hit points.",
            "[Sat Sep 05 10:00:02 2026] You have healed Legiteral for 80 points of health.",
        ] {
            assert!(
                parse_log_event(line, "Youngman").is_none(),
                "healing line must not produce a combat event: {line}"
            );
        }
    }

    #[test]
    fn parses_level_gains_and_losses() {
        let gained = parse_log_event(
            "[Mon Jul 27 11:46:40 2026] You have gained a level! Welcome to level 54!",
            "Tornel",
        );
        assert!(matches!(
            gained,
            Some(LogEvent::LevelChanged {
                level: 54,
                direction: LevelChangeKind::Gained,
                ..
            })
        ));

        let lost = parse_log_event(
            "[Mon Jul 27 12:46:40 2026] You have lost a level! You are now level 53!",
            "Tornel",
        );
        assert!(matches!(
            lost,
            Some(LogEvent::LevelChanged {
                level: 53,
                direction: LevelChangeKind::Lost,
                ..
            })
        ));
    }

    #[test]
    fn parses_experience_gain_messages() {
        for line in [
            "[Fri Oct 23 12:34:56 2026] You gain experience!!",
            "[Fri Oct 23 12:34:57 2026] You gain party experience!!",
        ] {
            assert!(matches!(
                parse_log_event(line, "Tester"),
                Some(LogEvent::ExperienceGained { .. })
            ));
        }
    }

    #[test]
    fn parses_game_time_as_minutes_since_midnight() {
        let morning = parse_log_event(
            "[Wed Oct 28 08:53:48 2026] Game Time: Tuesday, September 17, 3253 - 6 AM",
            "Utrido",
        );
        assert!(matches!(
            morning,
            Some(LogEvent::GameTime {
                ref game_date,
                minutes_since_midnight: 360,
                ..
            }) if game_date == "Tuesday, September 17, 3253"
        ));

        let midnight = parse_log_event(
            "[Wed Oct 28 08:53:48 2026] Game Time: Tuesday, September 17, 3253 - 12 AM",
            "Utrido",
        );
        assert!(matches!(
            midnight,
            Some(LogEvent::GameTime {
                minutes_since_midnight: 0,
                ..
            })
        ));

        let afternoon = parse_log_event(
            "[Wed Oct 28 08:53:48 2026] Game Time: Tuesday, September 17, 3253 - 1:15 PM",
            "Utrido",
        );
        assert!(matches!(
            afternoon,
            Some(LogEvent::GameTime {
                minutes_since_midnight: 795,
                ..
            })
        ));
    }

    #[test]
    fn parses_explicit_and_who_zone_evidence() {
        for (line, expected, evidence) in [
            (
                "[Fri Oct 23 12:34:56 2026] You have entered The Wakening Land.",
                "The Wakening Land",
                "entered",
            ),
            (
                "[Fri Oct 23 12:34:56 2026] Players in Eastern Wastes:",
                "Eastern Wastes",
                "who",
            ),
            (
                "[Fri Oct 23 12:34:56 2026] There are 12 players in Kael Drakkel.",
                "Kael Drakkel",
                "who",
            ),
        ] {
            assert!(matches!(
                parse_log_event(line, "Tester"),
                Some(LogEvent::ZoneChanged { zone_name, evidence: found, .. })
                    if zone_name == expected && found == evidence
            ));
        }
    }

    #[test]
    fn parses_player_location_without_floating_point_event_state() {
        assert!(matches!(
            parse_log_event(
                "[Thu Nov 05 22:12:34 2026] Your Location is 123.45, -67.89, 4.25",
                "Mapper"
            ),
            Some(LogEvent::PlayerLocation {
                north_south_milli: 123450,
                east_west_milli: -67890,
                elevation_milli: 4250,
                ..
            })
        ));
    }

    #[test]
    fn ignores_server_wide_who_population_as_zone_evidence() {
        assert!(parse_log_event(
            "[Sat Oct 31 08:17:12 2026] There are 2 players in EverQuest.",
            "Valmezz",
        )
        .is_none());
    }

    #[test]
    fn parses_remote_kills_credited_to_multiword_pets() {
        let event = parse_log_event(
            "[Sat Oct 31 08:17:12 2026] Grink has been slain by Guard McStinkles!",
            "Valmezz",
        );
        assert!(matches!(
            event,
            Some(LogEvent::MobSlain {
                ref mob_name,
                killer: Some(ref killer),
                ..
            }) if mob_name == "Grink" && killer == "Guard McStinkles"
        ));
    }

    #[test]
    fn parses_player_death_and_preserves_the_killer_name() {
        let event = parse_log_event(
            "[Tue Sep 01 12:31:21 2026] You have been slain by Overking Bathezid!",
            "Derpscleric",
        );
        assert!(matches!(
            event,
            Some(LogEvent::PlayerDeath { killer_name, .. })
                if killer_name == "Overking Bathezid"
        ));
    }

    #[test]
    fn parses_local_loot_with_character_resolution() {
        let event = parse_log_event(
            "[Mon Aug 03 07:09:18 2026] --You have looted a Tears of Prexus.--",
            "Youngman",
        );
        assert!(
            matches!(event, Some(LogEvent::Loot { ref looter, ref item_name, .. }) if looter == "Youngman" && item_name == "Tears of Prexus"),
            "{event:?}"
        );
    }

    #[test]
    fn parses_named_loot_without_article_in_item() {
        let event = parse_log_event(
            "[Mon Aug 03 07:09:18 2026] --Vinkledoo has looted a Tears of Prexus.--",
            "Youngman",
        );
        assert!(
            matches!(event, Some(LogEvent::Loot { looter, item_name, .. }) if looter == "Vinkledoo" && item_name == "Tears of Prexus")
        );
    }

    #[test]
    fn parses_plain_group_chat_as_an_item_candidate_and_presence_evidence() {
        let event = parse_log_event(
            "[Mon Aug 03 07:16:27 2026] Posed tells the group, 'hello'",
            "Youngman",
        );
        assert!(matches!(
            event,
            Some(LogEvent::LinkedItems {
                speaker,
                channel: ChatChannel::Group,
                message,
                item_names,
                ..
            }) if speaker == "Posed" && message == "'hello'" && item_names.is_empty()
        ));
    }

    #[test]
    fn parses_player_removal_as_a_full_group_clear() {
        let event = parse_log_event(
            "[Mon Aug 03 07:35:16 2026] You have been removed from the group.",
            "Youngman",
        );
        assert!(matches!(event, Some(LogEvent::GroupCleared { .. })));
    }

    #[test]
    fn parses_local_player_joining_a_group() {
        let event = parse_log_event(
            "[Wed Nov 04 05:58:51 2026] You have joined the group.",
            "Utrido",
        );
        assert!(matches!(
            event,
            Some(LogEvent::GroupChange {
                character,
                change: GroupChangeKind::Joined,
                ..
            }) if character == "Utrido"
        ));
    }

    #[test]
    fn parses_wts_and_wtb_auction_lines() {
        let wts = parse_log_event(
            "[Mon Aug 03 07:16:27 2026] Vinkledoo auctions, 'WTS This Item 1300 / That Item'",
            "Youngman",
        );
        assert!(
            matches!(wts, Some(LogEvent::MerchantListing { speaker, action: MerchantAction::Wts, message, .. }) if speaker == "Vinkledoo" && message == "WTS This Item 1300 / That Item")
        );

        let wtb = parse_log_event(
            "[Mon Aug 03 07:16:28 2026] You auction, \"WTB A Black Crown\"",
            "Youngman",
        );
        assert!(
            matches!(wtb, Some(LogEvent::MerchantListing { speaker, action: MerchantAction::Wtb, .. }) if speaker == "Youngman")
        );
    }

    #[test]
    fn parses_case_insensitive_and_flexible_cleric_heal_calls() {
        for (line, number, target) in [
            (
                "[Sat Sep 05 16:40:29 2026] Bakamore tells the guild, 'LoF 001 CH - Forsure'",
                1,
                Some("Forsure"),
            ),
            (
                "[Sat Sep 05 16:40:39 2026] Bakamore tells the guild, 'lof-002-ch: Forsure'",
                2,
                Some("Forsure"),
            ),
            (
                "[Sat Sep 05 16:40:49 2026] Bakamore tells the guild, 'LOF #003 CH'",
                3,
                None,
            ),
        ] {
            let event = parse_log_event(line, "Youngman");
            assert!(matches!(
                event,
                Some(LogEvent::ClericHealCall {
                    ref cleric_name,
                    call_number,
                    ref target_name,
                    ..
                }) if cleric_name == "Bakamore"
                    && call_number == number
                    && target_name.as_deref() == target
            ));
        }
    }

    #[test]
    fn ignores_cleric_heal_calls_outside_guild_chat() {
        for line in [
            "[Sat Sep 05 16:40:29 2026] Bakamore tells the group, 'LoF 001 CH - Forsure'",
            "[Sat Sep 05 16:40:39 2026] You tell your party, 'LoF 002 CH - Forsure'",
        ] {
            let event = parse_log_event(line, "Youngman");
            assert!(!matches!(event, Some(LogEvent::ClericHealCall { .. })));
        }

        let event = parse_log_event(
            "[Sat Sep 05 16:40:49 2026] You say to your guild, 'LoF 003 CH - Forsure'",
            "Youngman",
        );
        assert!(matches!(
            event,
            Some(LogEvent::ClericHealCall {
                cleric_name,
                call_number: 3,
                channel: ChatChannel::Guild,
                ..
            }) if cleric_name == "Youngman"
        ));
    }

    #[test]
    fn parses_flexible_guild_slow_calls_but_ignores_other_channels() {
        for (line, expected_speaker, expected_mob) in [
            ("[Sat Sep 05 16:40:29 2026] Shaman tells the guild, 'slow a mortiferous golem'", "Shaman", "a mortiferous golem"),
            ("[Sat Sep 05 16:40:30 2026] Shaman tells the guild, 'Slow landed on Tunare!'", "Shaman", "Tunare"),
            ("[Sat Sep 05 16:40:31 2026] You say to your guild, 'Derek the Vindicator is slowed'", "Tester", "Derek the Vindicator"),
        ] {
            let event = parse_log_event(line, "Tester");
            assert!(matches!(event, Some(LogEvent::GuildSlowCall { ref speaker_name, ref mob_name, .. }) if speaker_name == expected_speaker && mob_name == expected_mob));
        }
        assert!(!matches!(
            parse_log_event(
                "[Sat Sep 05 16:40:32 2026] Shaman tells the group, 'slow Tunare'",
                "Tester"
            ),
            Some(LogEvent::GuildSlowCall { .. })
        ));
    }

    #[test]
    fn parses_pet_attack_tells_with_multiword_names() {
        assert!(matches!(
            parse_log_event(
                "[Mon Sep 07 06:18:16 2026] Treasure Chest tells you, 'Attacking Grink Master.'",
                "Valmezz"
            ),
            Some(LogEvent::PetAttack { ref pet_name, ref target_name, .. })
                if pet_name == "Treasure Chest" && target_name == "Grink"
        ));
    }

    #[test]
    fn parses_incoming_tells_with_optional_bracketed_name() {
        let event = parse_log_event(
            "[Mon Aug 03 07:16:29 2026] [Posed] tells you, \"I will buy that\"",
            "Youngman",
        );
        assert!(
            matches!(event, Some(LogEvent::DirectTell { speaker, message, .. }) if speaker == "Posed" && message == "I will buy that")
        );
    }

    #[test]
    fn parses_plain_and_clickable_trade_offers() {
        let article_prefixed_item = parse_log_event(
            "[Mon Jul 27 11:46:40 2026] Tornel has offered you a A Blue Throne.",
            "Youngman",
        );
        assert!(matches!(
            article_prefixed_item,
            Some(LogEvent::TradeOffer { offerer, item_names, .. })
                if offerer == "Tornel" && item_names == vec!["A Blue Throne"]
        ));

        let plain = parse_log_event(
            "[Mon Aug 03 07:16:29 2026] [Posed] has offered you a Blue Diamond.",
            "Youngman",
        );
        assert!(matches!(
            plain,
            Some(LogEvent::TradeOffer { offerer, item_names, .. })
                if offerer == "Posed" && item_names == vec!["Blue Diamond"]
        ));

        let first = format!("\u{12}{}A Blue Crown\u{12}", "0".repeat(45));
        let second = format!("\u{12}{}Blue Diamond\u{12}", "A".repeat(45));
        let linked = parse_log_event(
            &format!("[Mon Aug 03 07:16:30 2026] Posed has offered you {first} and {second}."),
            "Youngman",
        );
        assert!(matches!(
            linked,
            Some(LogEvent::TradeOffer { offerer, item_names, .. })
                if offerer == "Posed" && item_names == vec!["A Blue Crown", "Blue Diamond"]
        ));
    }

    #[test]
    fn parses_multiple_group_item_links_and_resolves_you() {
        let first = format!("\u{12}{}A Blue Crown\u{12}", "0".repeat(45));
        let second = format!("\u{12}{}      Tears of Prexus \u{12}", "A".repeat(45));
        let line =
            format!("[Mon Aug 03 07:16:30 2026] You tell your party, 'Look: {first} / {second}'");
        let event = parse_log_event(&line, "Youngman");
        assert!(matches!(
            event,
            Some(LogEvent::LinkedItems {
                speaker,
                channel: ChatChannel::Group,
                item_names,
                ..
            }) if speaker == "Youngman"
                && item_names == vec!["A Blue Crown", "Tears of Prexus"]
        ));
    }

    #[test]
    fn parses_catalog_independent_rotting_item_mention() {
        let event = parse_log_event(
            "[Tue Sep 08 08:48:06 2026] Tranquellious tells the guild, 'Gleaming Serrated Blade rotting in CoM. 5m25s'",
            "Derpscleric",
        );
        assert!(matches!(
            event,
            Some(LogEvent::LinkedItems { ref speaker, ref item_names, channel: ChatChannel::Guild, .. })
                if speaker == "Tranquellious" && item_names == &["Gleaming Serrated Blade"]
        ));
        assert!(extract_contextual_item_mentions("'It is rotting nearby'").is_empty());
    }
    #[test]
    fn parses_named_guild_item_link() {
        let link = format!("\u{12}{}White Dragon Scale\u{12}", "1".repeat(45));
        let line = format!("[Mon Aug 03 07:16:31 2026] Posed tells the guild, '{link}'");
        let event = parse_log_event(&line, "Youngman");
        assert!(matches!(
            event,
            Some(LogEvent::LinkedItems {
                speaker,
                channel: ChatChannel::Guild,
                item_names,
                ..
            }) if speaker == "Posed" && item_names == vec!["White Dragon Scale"]
        ));
    }

    #[test]
    fn parses_outgoing_guild_item_link() {
        let link = format!("\u{12}{}White Dragon Scale\u{12}", "1".repeat(45));
        let line =
            format!("[Mon Aug 03 07:16:31 2026] You say to your guild, 'Check this: {link}'");
        let event = parse_log_event(&line, "Youngman");
        assert!(matches!(
            event,
            Some(LogEvent::LinkedItems {
                speaker,
                channel: ChatChannel::Guild,
                item_names,
                ..
            }) if speaker == "Youngman" && item_names == vec!["White Dragon Scale"]
        ));
    }

    #[test]
    fn extracts_live_and_social_button_link_layouts() {
        let live = format!("\u{12}{}A Black Crown\u{12}", "0".repeat(45));
        let padded = format!(
            "\u{12}{}      Water Sprinkler of Nem Ankh \u{12}",
            "F".repeat(45)
        );

        assert_eq!(
            extract_item_links(&format!("'{live} / {padded}'")),
            vec!["A Black Crown", "Water Sprinkler of Nem Ankh"]
        );
    }

    #[test]

    fn parses_dot_attribution_clues() {
        assert!(matches!(
            parse_log_event(
                "[Sun Sep 06 12:59:54 2026] You begin casting Dawncall.",
                "Asquatii"
            ),
            Some(LogEvent::SpellCastStarted { ref spell_name, .. }) if spell_name == "Dawncall"
        ));
        assert!(matches!(
            parse_log_event(
                "[Sun Sep 06 12:59:59 2026] Your Dawncall begins to glow.",
                "Asquatii"
            ),
            Some(LogEvent::ItemGlow { owner_name: Some(ref owner), ref item_name, .. })
                if owner == "Asquatii" && item_name == "Dawncall"
        ));
        assert!(matches!(
            parse_log_event(
                "[Fri May 09 10:12:39 2025] Your spell is interrupted.",
                "Asquatii"
            ),
            Some(LogEvent::SpellInterrupted { .. })
        ));
        assert!(matches!(
            parse_log_event(
                "[Sun Sep 06 13:00:28 2026] Asquatii tries to crush a mortiferous golem, but a mortiferous golem ripostes!",
                "Youngman"
            ),
            Some(LogEvent::CombatAttempt { ref attacker_name, ref mob_name, ref attack, .. })
                if attacker_name == "Asquatii" && mob_name == "a mortiferous golem" && attack == "crush"
        ));
        assert!(matches!(
            parse_log_event(
                "[Mon Sep 07 12:47:42 2026] You try to crush a helot spectre, but a helot spectre blocks!",
                "Valmez"
            ),
            Some(LogEvent::CombatAttempt { ref attacker_name, ref mob_name, ref attack, .. })
                if attacker_name == "Valmez" && mob_name == "a helot spectre" && attack == "crush"
        ));
        assert!(matches!(
            parse_log_event(
                "[Sun Sep 06 11:51:43 2026] You try to crush a helot spectre, but miss!",
                "Valmez"
            ),
            Some(LogEvent::CombatAttempt { ref attacker_name, ref mob_name, ref attack, .. })
                if attacker_name == "Valmez" && mob_name == "a helot spectre" && attack == "crush"
        ));
    }
    #[test]
    fn parses_local_spell_resist_resolutions() {
        assert!(matches!(
            parse_log_event(
                "[Sun Sep 06 12:59:57 2026] Your target resisted the Dawncall spell.",
                "Asquatii"
            ),
            Some(LogEvent::SpellResisted { ref spell_name, target_name: None, .. })
                if spell_name == "Dawncall"
        ));
        assert!(matches!(
            parse_log_event(
                "[Sun Sep 06 12:59:57 2026] Hexbone skeleton resisted your Dawncall spell.",
                "Asquatii"
            ),
            Some(LogEvent::SpellResisted { ref spell_name, target_name: Some(ref target), .. })
                if spell_name == "Dawncall" && target == "Hexbone skeleton"
        ));
    }
}
