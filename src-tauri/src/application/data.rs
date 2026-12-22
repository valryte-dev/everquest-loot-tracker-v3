use chrono::Local;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, BufReader},
    path::Path,
};

use super::{
    combat_metrics::{self, EncounterSpellMetrics},
    eq_time,
    live_combat_model::LiveCombatModel,
};

use crate::{
    domain::{
        inventory::parse_inventory,
        log_events::{parse_log_event, LogEvent},
    },
    infrastructure::database::Database,
};

fn names(value: Option<String>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split('\u{1f}')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

fn payouts(value: Option<String>) -> Vec<Value> {
    value
        .unwrap_or_default()
        .split('\u{1f}')
        .filter_map(|entry| {
            let (name, paid_at) = entry.split_once('\u{1e}')?;
            Some(json!({"name":name,"paidAt":paid_at}))
        })
        .collect()
}

fn page_fields(page: &str) -> &'static [&'static str] {
    match page {
        "live" => &["loot", "tracked", "items", "mobs"],
        "live-stream" => &["loot"],
        "linked" => &["linkedLoot"],
        "tracked" => &["tracked"],
        "death-reports" => &["deathReports"],
        "damage" => &["damageEncounters", "clericHealCalls", "guildSlowCalls"],
        "dps-calculator" => &["inventory", "characterProfiles"],
        "merchant" => &["merchant"],
        "splits" => &["splits", "history", "aliases", "items", "mobs"],
        "compounds" => &[
            "compound",
            "items",
            "inventory",
            "members",
            "splits",
            "aliases",
            "wts",
        ],
        "characters" => &[
            "inventory",
            "spells",
            "items",
            "compound",
            "characterProfiles",
        ],
        "wardrobe" => &["items"],
        "portrait-studio" => &["inventory", "characterProfiles"],
        "spells" => &["spells", "items"],
        "gems" => &["inventory"],
        "quest-items" => &["inventory", "questCatalog"],
        "spell-research" => &["inventory", "researchCatalog"],
        "imports" => &["imports"],
        "wts" => &["wts", "inventory", "items"],
        "items" => &["items"],
        "system" => &["aliases", "imports"],
        "logs" => &["logs"],
        _ => &[],
    }
}

pub fn snapshot(database: &Database) -> Result<Value, String> {
    snapshot_selected(database, None)
}

fn snapshot_selected(database: &Database, page: Option<&str>) -> Result<Value, String> {
    let wants = |key: &str| {
        page.map(|value| page_fields(value).contains(&key))
            .unwrap_or(true)
    };
    let connection = database.connect().map_err(|error| error.to_string())?;
    let mut settings = Map::new();
    {
        let mut statement = connection
            .prepare("SELECT key, value FROM app_settings ORDER BY key")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (key, value) = row.map_err(|error| error.to_string())?;
            settings.insert(key, Value::String(value));
        }
    }

    let members = query_values(
        &connection,
        "SELECT known_members.id, known_members.name, current_group.member_id IS NOT NULL
         FROM known_members LEFT JOIN current_group ON current_group.member_id = known_members.id
         ORDER BY current_group.member_id IS NULL, known_members.name COLLATE NOCASE",
        |row| {
            Ok(
                json!({"id": row.get::<_, i64>(0)?, "name": row.get::<_, String>(1)?, "active": row.get::<_, bool>(2)?}),
            )
        },
    )?;

    let quest_usage_index = if wants("loot") || wants("linkedLoot") {
        Some(super::quest_catalog::usage_index(&connection)?)
    } else {
        None
    };

    let loot_limit = if page == Some("live-stream") {
        100
    } else {
        1000
    };
    let loot_sql = format!(
        "SELECT d.id,d.happened_at,d.item_name,COALESCE(m.name,d.mob_name),d.looter_name,
                rv.value_pp,rv.value_basis,COALESCE(rv.sample_count,0),COALESCE(d.item_id,rv.item_id),
                EXISTS(SELECT 1 FROM split_loot_items s WHERE s.loot_drop_id=d.id),
                (SELECT GROUP_CONCAT(member_name,char(31)) FROM loot_drop_members lm WHERE lm.loot_drop_id=d.id)
         FROM loot_drops d
         LEFT JOIN mobs m ON m.id=d.mob_id
         LEFT JOIN item_name_resolutions ni ON ni.item_name=d.item_name COLLATE NOCASE
         LEFT JOIN resolved_item_values rv ON rv.item_id=COALESCE(d.item_id,ni.item_id)
         ORDER BY d.happened_at DESC,d.id DESC LIMIT {loot_limit}"
    );
    let loot = query_values_if(wants("loot"), &connection, &loot_sql, |row| {
        let item_name = row.get::<_, String>(2)?;
        let item_id = row.get::<_, Option<i64>>(8)?;
        let quest_uses = quest_usage_index
            .as_ref()
            .map(|index| index.lookup(item_id, &item_name))
            .unwrap_or_default();
        Ok(json!({
            "id": row.get::<_, i64>(0)?, "happenedAt": row.get::<_, String>(1)?,
            "itemName":item_name,"mobName":row.get::<_,Option<String>>(3)?,
            "looterName":row.get::<_,Option<String>>(4)?,"valuePp":row.get::<_,Option<i64>>(5)?,
            "valueBasis":row.get::<_,Option<String>>(6)?,"valueSamples":row.get::<_,i64>(7)?,
            "itemId":item_id,"splitListed":row.get::<_,bool>(9)?,
            "attendees":names(row.get::<_,Option<String>>(10)?),"questUses":quest_uses
        }))
    })?;

    let splits = query_values_if(wants("splits"),
        &connection,
        "SELECT 'manual:'||s.id,s.item_name,s.added_at,m.name,s.looter_name,s.payout_value_pp,
                rv.value_pp,rv.value_basis,COALESCE(rv.sample_count,0),
                (SELECT GROUP_CONCAT(member_name,char(31)) FROM manual_split_list_members x WHERE x.split_list_item_id=s.id),
                COALESCE(s.item_id,ni.item_id)
         FROM manual_split_list_items s LEFT JOIN mobs m ON m.id=s.mob_id
         LEFT JOIN item_name_resolutions ni ON ni.item_name=s.item_name COLLATE NOCASE
         LEFT JOIN resolved_item_values rv ON rv.item_id=COALESCE(s.item_id,ni.item_id)
         UNION ALL
         SELECT 'loot:'||s.loot_drop_id,s.item_name,s.added_at,s.mob_name,s.looter_name,s.payout_value_pp,
                rv.value_pp,rv.value_basis,COALESCE(rv.sample_count,0),
                (SELECT GROUP_CONCAT(member_name,char(31)) FROM split_loot_members x WHERE x.split_loot_item_id=s.id),
                COALESCE(s.item_id,ni.item_id)
         FROM split_loot_items s
         LEFT JOIN item_name_resolutions ni ON ni.item_name=s.item_name COLLATE NOCASE
         LEFT JOIN resolved_item_values rv ON rv.item_id=COALESCE(s.item_id,ni.item_id)
         ORDER BY 3 DESC",
        |row| Ok(json!({
            "key": row.get::<_, String>(0)?, "itemName": row.get::<_, String>(1)?, "addedAt": row.get::<_, String>(2)?,
            "mobName": row.get::<_, Option<String>>(3)?, "looterName": row.get::<_, Option<String>>(4)?,
            "payoutValuePp":row.get::<_,Option<i64>>(5)?,"marketValuePp":row.get::<_,Option<i64>>(6)?,
            "marketValueBasis":row.get::<_,Option<String>>(7)?,"marketValueSamples":row.get::<_,i64>(8)?,
            "attendees":names(row.get::<_,Option<String>>(9)?),"itemId":row.get::<_,Option<i64>>(10)?
        })),
    )?;

    let tracked = query_values_if(wants("tracked"),
        &connection,
        "SELECT t.id,t.source_loot_id,t.happened_at,t.item_name,t.mob_name,t.looter_name,
                COALESCE(rv.value_pp,t.value_pp),t.tracked_at,
                (SELECT GROUP_CONCAT(member_name,char(31)) FROM tracked_loot_members x WHERE x.tracked_loot_item_id=t.id),
                COALESCE(rv.value_basis,CASE WHEN t.value_pp>0 THEN 'saved estimate' END),COALESCE(rv.sample_count,0)
         FROM tracked_loot_items t LEFT JOIN item_name_resolutions ni ON ni.item_name=t.item_name COLLATE NOCASE
         LEFT JOIN resolved_item_values rv ON rv.item_id=COALESCE(t.item_id,ni.item_id)
         ORDER BY t.happened_at DESC,t.id DESC LIMIT 2000",
        |row| Ok(json!({
            "id":row.get::<_,i64>(0)?,"sourceLootId":row.get::<_,Option<i64>>(1)?,"happenedAt":row.get::<_,String>(2)?,
            "itemName":row.get::<_,String>(3)?,"mobName":row.get::<_,Option<String>>(4)?,"looterName":row.get::<_,Option<String>>(5)?,
            "valuePp":row.get::<_,Option<i64>>(6)?,"trackedAt":row.get::<_,String>(7)?,
            "attendees":names(row.get::<_,Option<String>>(8)?),"valueBasis":row.get::<_,Option<String>>(9)?,
            "valueSamples":row.get::<_,i64>(10)?
        })),
    )?;

    let history = query_values_if(wants("history"),
        &connection,
        "SELECT h.id,h.item_name,h.mob_name,h.looter_name,h.value_pp,h.disposition,h.note,h.completed_at,h.payout_status,h.paid_at,
                (SELECT GROUP_CONCAT(member_name,char(31)) FROM completed_split_members x WHERE x.completed_split_item_id=h.id),
                (SELECT GROUP_CONCAT(member_name||char(30)||paid_at,char(31)) FROM completed_split_payouts p WHERE p.completed_split_item_id=h.id)
         FROM completed_split_items h ORDER BY h.completed_at DESC,h.id DESC LIMIT 2000",
        |row| Ok(json!({
            "id":row.get::<_,i64>(0)?,"itemName":row.get::<_,String>(1)?,"mobName":row.get::<_,Option<String>>(2)?,
            "looterName":row.get::<_,Option<String>>(3)?,"valuePp":row.get::<_,i64>(4)?,"disposition":row.get::<_,String>(5)?,
            "note":row.get::<_,String>(6)?,"completedAt":row.get::<_,String>(7)?,"payoutStatus":row.get::<_,String>(8)?,
            "paidAt":row.get::<_,Option<String>>(9)?,"attendees":names(row.get::<_,Option<String>>(10)?),
            "payouts":payouts(row.get::<_,Option<String>>(11)?)
        })),
    )?;

    let items = query_values_if(
        wants("items"),
        &connection,
        "SELECT m.item_id,m.item_name,COALESCE(rv.value_pp,0),COALESCE(rv.sample_count,0),
                COALESCE(rv.last_seen,m.updated_at),COALESCE(rv.is_manual,0),m.source,rv.value_basis
         FROM master_items m LEFT JOIN resolved_item_values rv ON rv.item_id=m.item_id
        ORDER BY m.item_name COLLATE NOCASE LIMIT 10000",
        |row| {
            let item_id = row.get::<_, i64>(0)?;
            let item_name = row.get::<_, String>(1)?;
            let icon_id =
                crate::infrastructure::item_icon_catalog::icon_id(Some(item_id), &item_name);
            Ok(
                json!({"id":item_id,"name":item_name,"iconId":icon_id,"valuePp":row.get::<_,i64>(2)?,
            "count30d":row.get::<_,i64>(3)?,"lastSeen":row.get::<_,String>(4)?,"manual":row.get::<_,bool>(5)?,
            "source":row.get::<_,String>(6)?,"valueBasis":row.get::<_,Option<String>>(7)?}),
            )
        },
    )?;

    let inventory = query_values_if(wants("inventory"),
        &connection,
        "SELECT c.name,c.imported_at,i.id,i.location,i.item_name,COALESCE(i.item_id,ni.item_id),i.item_count,i.slots,
                rv.value_pp,rv.value_basis,COALESCE(rv.sample_count,0)
         FROM inventory_characters c JOIN inventory_items i ON i.character_id=c.id
         LEFT JOIN item_name_resolutions ni ON ni.item_name=i.item_name COLLATE NOCASE
         LEFT JOIN resolved_item_values rv ON rv.item_id=COALESCE(i.item_id,ni.item_id)
         ORDER BY c.name COLLATE NOCASE,i.sort_order",
        |row| {
            let item_name = row.get::<_, String>(4)?;
            let item_id = row.get::<_, Option<i64>>(5)?;
            let icon_id = crate::infrastructure::item_icon_catalog::icon_id(item_id, &item_name);
            let appearance = crate::infrastructure::item_appearance_catalog::appearance(item_id, &item_name);
            Ok(json!({"character":row.get::<_,String>(0)?,"importedAt":row.get::<_,String>(1)?,"id":row.get::<_,i64>(2)?,
                "location":row.get::<_,String>(3)?,"itemName":item_name,"itemId":item_id,"iconId":icon_id,
                "material":appearance.as_ref().map(|value| value.material),"idFile":appearance.as_ref().and_then(|value| value.id_file.clone()),
                "color":appearance.as_ref().map(|value| value.color),
                "itemType":appearance.as_ref().and_then(|value| value.item_type),
                "count":row.get::<_,i64>(6)?,"slots":row.get::<_,Option<i64>>(7)?,"valuePp":row.get::<_,Option<i64>>(8)?,
                "valueBasis":row.get::<_,Option<String>>(9)?,"valueSamples":row.get::<_,i64>(10)?}))
        },
    )?;
    let quest_catalog = if wants("questCatalog") {
        super::quest_catalog::snapshot(&connection)?
    } else {
        Vec::new()
    };

    let research_catalog = if wants("researchCatalog") {
        super::spell_research::snapshot(&connection)?
    } else {
        Vec::new()
    };

    let spells = query_values_if(wants("spells"),
        &connection,
        "SELECT c.name,c.imported_at,s.slot_number,s.spell_name FROM spellbook_characters c
         JOIN spellbook_spells s ON s.character_id=c.id ORDER BY c.name COLLATE NOCASE,s.sort_order",
        |row| Ok(json!({"character":row.get::<_,String>(0)?,"importedAt":row.get::<_,String>(1)?,
            "slot":row.get::<_,Option<i64>>(2)?,"spellName":row.get::<_,String>(3)?})),
    )?;
    let character_profiles = query_values_if(
        wants("characterProfiles"),
        &connection,
        "WITH character_names(name) AS (
             SELECT name FROM inventory_characters
             UNION SELECT name FROM spellbook_characters
             UNION SELECT character_name FROM activity_level_history
             UNION SELECT character_name FROM character_profiles
         ),
         latest_levels AS (
             SELECT character_name,level,happened_at,
                    ROW_NUMBER() OVER (
                        PARTITION BY character_name COLLATE NOCASE
                        ORDER BY happened_at DESC,id DESC
                    ) AS position
             FROM activity_level_history
         )
         SELECT n.name,
                COALESCE(p.race_code,'hu'),
                COALESCE(p.gender,'m'),
                COALESCE(p.class_code,''),
                p.level_override,
                l.level,
                COALESCE(p.level_override,l.level),
                CASE WHEN p.level_override IS NOT NULL THEN 'manual'
                     WHEN l.level IS NOT NULL THEN 'logs'
                     ELSE 'unknown' END,
                p.updated_at,
                l.happened_at
         FROM character_names n
         LEFT JOIN character_profiles p ON p.character_name=n.name COLLATE NOCASE
         LEFT JOIN latest_levels l ON l.character_name=n.name COLLATE NOCASE AND l.position=1
         ORDER BY n.name COLLATE NOCASE",
        |row| {
            Ok(json!({
                "character":row.get::<_,String>(0)?,
                "race":row.get::<_,String>(1)?,
                "gender":row.get::<_,String>(2)?,
                "classCode":row.get::<_,String>(3)?,
                "levelOverride":row.get::<_,Option<i64>>(4)?,
                "parsedLevel":row.get::<_,Option<i64>>(5)?,
                "level":row.get::<_,Option<i64>>(6)?,
                "levelSource":row.get::<_,String>(7)?,
                "updatedAt":row.get::<_,Option<String>>(8)?,
                "levelObservedAt":row.get::<_,Option<String>>(9)?
            }))
        },
    )?;

    let wts = query_values_if(wants("wts"),
        &connection,
        "SELECT g.id,g.character_name,g.name,g.created_at,g.updated_at,
                (SELECT GROUP_CONCAT(item_name,char(31)) FROM wts_group_items i WHERE i.wts_group_id=g.id ORDER BY i.sort_order),
                (SELECT GROUP_CONCAT(COALESCE(item_id,0),char(31)) FROM wts_group_items i WHERE i.wts_group_id=g.id ORDER BY i.sort_order)
         FROM wts_groups g ORDER BY g.character_name COLLATE NOCASE,g.updated_at DESC",
        |row| Ok(json!({"id":row.get::<_,i64>(0)?,"character":row.get::<_,String>(1)?,"name":row.get::<_,String>(2)?,
            "createdAt":row.get::<_,String>(3)?,"updatedAt":row.get::<_,String>(4)?,"items":names(row.get::<_,Option<String>>(5)?),
            "itemIds":names(row.get::<_,Option<String>>(6)?).iter().map(|v|v.parse::<i64>().ok()).collect::<Vec<_>>()})),
    )?;

    let aliases = query_values_if(wants("aliases"),
        &connection,
        "SELECT alias_name,canonical_name FROM character_aliases ORDER BY canonical_name COLLATE NOCASE,alias_name COLLATE NOCASE",
        |row| Ok(json!({"alias":row.get::<_,String>(0)?,"canonical":row.get::<_,String>(1)?})),
    )?;
    let mobs = query_values_if(
        wants("mobs"),
        &connection,
        "SELECT name FROM mobs ORDER BY name COLLATE NOCASE",
        |row| Ok(json!(row.get::<_, String>(0)?)),
    )?;
    let logs = query_values_if(wants("logs"),
        &connection,
        "SELECT id,happened_at,level,area,message FROM application_logs ORDER BY id DESC LIMIT 1000",
        |row| Ok(json!({"id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,"level":row.get::<_,String>(2)?,
            "area":row.get::<_,String>(3)?,"message":row.get::<_,String>(4)?})),
    )?;
    let imports = query_values_if(wants("imports"),
        &connection,
        "SELECT id,happened_at,file_name,status,review_url,detail FROM import_uploads ORDER BY id DESC LIMIT 500",
        |row| Ok(json!({"id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
            "fileName":row.get::<_,String>(2)?,"status":row.get::<_,String>(3)?,
            "reviewUrl":row.get::<_,Option<String>>(4)?,"detail":row.get::<_,Option<String>>(5)?})),
    )?;
    let merchant_item_values = query_values_if(wants("merchant"),
        &connection,
        "SELECT i.merchant_message_id,i.id,i.item_name,COALESCE(i.item_id,ni.item_id),i.asking_price_pp,
                rv.value_pp,COALESCE(rv.sample_count,0),rv.value_basis
         FROM merchant_message_items i
         LEFT JOIN item_name_resolutions ni ON ni.item_name=i.item_name COLLATE NOCASE
         LEFT JOIN resolved_item_values rv ON rv.item_id=COALESCE(i.item_id,ni.item_id)
         WHERE i.merchant_message_id IN (SELECT id FROM merchant_messages ORDER BY id DESC LIMIT 2000)
         ORDER BY i.merchant_message_id DESC,i.sort_order",
        |row| Ok(json!({"messageId":row.get::<_,i64>(0)?,"id":row.get::<_,i64>(1)?,
            "itemName":row.get::<_,String>(2)?,"itemId":row.get::<_,Option<i64>>(3)?,
            "askingPricePp":row.get::<_,Option<i64>>(4)?,"marketValuePp":row.get::<_,Option<i64>>(5)?,
            "marketCount30d":row.get::<_,i64>(6)?,"marketValueBasis":row.get::<_,Option<String>>(7)?})),
    )?;
    let mut merchant_items: HashMap<i64, Vec<Value>> = HashMap::new();
    for item in merchant_item_values {
        if let Some(message_id) = item.get("messageId").and_then(Value::as_i64) {
            merchant_items.entry(message_id).or_default().push(item);
        }
    }
    let merchant = query_values_if(wants("merchant"),
        &connection,
        "SELECT id,happened_at,kind,speaker_name,message FROM merchant_messages ORDER BY happened_at DESC,id DESC LIMIT 2000",
        |row| {
            let id = row.get::<_, i64>(0)?;
            Ok(json!({"id":id,"happenedAt":row.get::<_,String>(1)?,"kind":row.get::<_,String>(2)?,
                "speakerName":row.get::<_,String>(3)?,"message":row.get::<_,String>(4)?,
                "items":merchant_items.get(&id).cloned().unwrap_or_default()}))
        },
    )?;
    let linked_loot = query_values_if(
        wants("linkedLoot"),
        &connection,
        "SELECT l.id,l.happened_at,l.channel,l.speaker_name,l.item_name,COALESCE(l.item_id,ni.item_id),
                rv.value_pp,COALESCE(rv.sample_count,0),rv.value_basis
         FROM linked_loot_items l
         LEFT JOIN item_name_resolutions ni ON ni.item_name=l.item_name COLLATE NOCASE
         LEFT JOIN resolved_item_values rv ON rv.item_id=COALESCE(l.item_id,ni.item_id)
         ORDER BY l.happened_at DESC,l.id DESC LIMIT 5000",
        |row| {
            let item_name = row.get::<_, String>(4)?;
            let item_id = row.get::<_, Option<i64>>(5)?;
            let quest_uses = quest_usage_index
                .as_ref()
                .map(|index| index.lookup(item_id, &item_name))
                .unwrap_or_default();
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "channel":row.get::<_,String>(2)?,"speakerName":row.get::<_,String>(3)?,
                "itemName":item_name,"itemId":item_id,
                "valuePp":row.get::<_,Option<i64>>(6)?,"count30d":row.get::<_,i64>(7)?,
                "valueBasis":row.get::<_,Option<String>>(8)?,"questUses":quest_uses
            }))
        },
    )?;
    let cleric_heal_calls = query_values_if(
        wants("clericHealCalls"),
        &connection,
        "SELECT id,happened_at,character_name,cleric_name,call_number,target_name,
                channel,message,source_file
         FROM cleric_heal_calls
         WHERE LOWER(channel)='guild'
         ORDER BY happened_at DESC,id DESC LIMIT 5000",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "character":row.get::<_,String>(2)?,"clericName":row.get::<_,String>(3)?,
                "callNumber":row.get::<_,i64>(4)?,"targetName":row.get::<_,Option<String>>(5)?,
                "channel":row.get::<_,String>(6)?,"message":row.get::<_,String>(7)?,
                "sourceFile":row.get::<_,String>(8)?
            }))
        },
    )?;
    let guild_slow_calls = query_values_if(
        wants("guildSlowCalls"),
        &connection,
        "SELECT id,happened_at,character_name,speaker_name,mob_name,message,source_file
         FROM guild_slow_calls
         ORDER BY happened_at DESC,id DESC LIMIT 500",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "character":row.get::<_,String>(2)?,"speakerName":row.get::<_,String>(3)?,
                "mobName":row.get::<_,String>(4)?,"message":row.get::<_,String>(5)?,
                "sourceFile":row.get::<_,String>(6)?
            }))
        },
    )?;
    let death_reports = query_values_if(
        wants("deathReports"),
        &connection,
        "SELECT d.id,d.happened_at,d.character_name,d.killer_name,d.source_file,
                COUNT(e.sequence_number)
         FROM death_reports d
         LEFT JOIN death_report_entries e ON e.death_report_id=d.id
         GROUP BY d.id
         ORDER BY d.happened_at DESC,d.id DESC",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "character":row.get::<_,String>(2)?,"killerName":row.get::<_,String>(3)?,
                "sourceFile":row.get::<_,String>(4)?,"contextCount":row.get::<_,i64>(5)?
            }))
        },
    )?;

    let (damage_encounter_count, damage_distinct_mob_count) = if wants("damageEncounters") {
        (
            connection
                .query_row("SELECT COUNT(*) FROM damage_encounters", [], |row| {
                    row.get::<_, i64>(0)
                })
                .map_err(|error| error.to_string())?,
            connection
                .query_row(
                    "SELECT COUNT(DISTINCT mob_name COLLATE NOCASE) FROM damage_encounters",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|error| error.to_string())?,
        )
    } else {
        (0, 0)
    };
    let damage_attack_types = if wants("damageEncounters") {
        super::damage_analytics::attack_type_metrics(&connection)?
    } else {
        Vec::new()
    };

    let mut damage_encounters = query_values_if(wants("damageEncounters"),
        &connection,
        "SELECT e.id,e.character_name,e.mob_name,e.started_at,e.ended_at,e.last_damage_at,
                e.total_damage,e.melee_damage,e.spell_damage,e.hit_count,e.max_hit,e.outcome,e.source_file,
                (SELECT GROUP_CONCAT(name,char(31)) FROM (
                    SELECT w.primary_weapon_name AS name
                    FROM damage_events de JOIN character_weapon_loadouts w ON w.id=de.weapon_loadout_id
                    WHERE de.encounter_id=e.id AND COALESCE(w.primary_weapon_name,'')<>''
                    UNION
                    SELECT w.secondary_weapon_name AS name
                    FROM damage_events de JOIN character_weapon_loadouts w ON w.id=de.weapon_loadout_id
                    WHERE de.encounter_id=e.id AND COALESCE(w.secondary_weapon_name,'')<>''
                )),
                (SELECT json_group_array(json_object(
                    'name',attacker_name,'totalDamage',total_damage,'hitCount',hit_count,
                    'firstDamageAt',first_damage_at,'lastDamageAt',last_damage_at
                )) FROM (
                    SELECT attacker_name,total_damage,hit_count,first_damage_at,last_damage_at
                    FROM damage_participant_summaries WHERE encounter_id=e.id
                    UNION ALL
                    SELECT COALESCE(NULLIF(de.attacker_name,''),'Unknown'),SUM(de.damage),COUNT(*),MIN(de.happened_at),MAX(de.happened_at)
                    FROM damage_events de
                    WHERE de.encounter_id=e.id AND NOT EXISTS(SELECT 1 FROM damage_participant_summaries WHERE encounter_id=e.id)
                    GROUP BY COALESCE(NULLIF(de.attacker_name,''),'Unknown') COLLATE NOCASE
                    ORDER BY total_damage DESC,attacker_name COLLATE NOCASE
                )),
                COALESCE((SELECT SUM(damage) FROM damage_received_events WHERE encounter_id=e.id),0),
                COALESCE((SELECT COUNT(*) FROM damage_received_events WHERE encounter_id=e.id),0),
                COALESCE((SELECT MAX(damage) FROM damage_received_events WHERE encounter_id=e.id),0),
                (SELECT json_group_array(json_object(
                    'name',target_name,'totalDamage',total_damage,'hitCount',hit_count,
                    'maxHit',max_hit,'firstDamageAt',first_damage_at,'lastDamageAt',last_damage_at
                )) FROM (
                    SELECT target_name,total_damage,hit_count,max_hit,first_damage_at,last_damage_at
                    FROM damage_target_summaries WHERE encounter_id=e.id
                    UNION ALL
                    SELECT target_name,SUM(damage),COUNT(*),MAX(damage),MIN(happened_at),MAX(happened_at)
                    FROM damage_received_events
                    WHERE encounter_id=e.id AND NOT EXISTS(SELECT 1 FROM damage_target_summaries WHERE encounter_id=e.id)
                    GROUP BY target_name COLLATE NOCASE
                    ORDER BY total_damage DESC,target_name COLLATE NOCASE
                )),e.is_protected,e.protected_at
         FROM damage_encounters e ORDER BY e.started_at DESC,e.id DESC LIMIT 5000",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"character":row.get::<_,String>(1)?,
                "mobName":row.get::<_,String>(2)?,"startedAt":row.get::<_,String>(3)?,
                "endedAt":row.get::<_,Option<String>>(4)?,"lastDamageAt":row.get::<_,String>(5)?,
                "totalDamage":row.get::<_,i64>(6)?,"meleeDamage":row.get::<_,i64>(7)?,
                "spellDamage":row.get::<_,i64>(8)?,"hitCount":row.get::<_,i64>(9)?,
                "maxHit":row.get::<_,i64>(10)?,"outcome":row.get::<_,String>(11)?,
                "sourceFile":row.get::<_,String>(12)?,
                "weapons":names(row.get::<_,Option<String>>(13)?),
                "players":row.get::<_,Option<String>>(14)?
                    .and_then(|value|serde_json::from_str::<Value>(&value).ok())
                    .unwrap_or_else(||json!([])),
                "incomingDamage":row.get::<_,i64>(15)?,
                "incomingHitCount":row.get::<_,i64>(16)?,
                "incomingMaxHit":row.get::<_,i64>(17)?,
                "damageTargets":row.get::<_,Option<String>>(18)?
                    .and_then(|value|serde_json::from_str::<Value>(&value).ok())
                    .unwrap_or_else(||json!([])),
                "isProtected":row.get::<_,bool>(19)?,
                "protectedAt":row.get::<_,Option<String>>(20)?
            }))
        },
    )?;

    if wants("damageEncounters") {
        attach_active_dots(&connection, &mut damage_encounters)?;
        attach_spell_metrics(&connection, &mut damage_encounters)?;
        attach_tracked_spells(&connection, &mut damage_encounters)?;
    }
    let current_weapon_loadout = if wants("damageEncounters") {
        if let Some(character) = settings
            .get("active_character")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            connection
                .query_row(
                    "SELECT captured_at,primary_weapon_name,primary_item_id,secondary_weapon_name,secondary_item_id
                     FROM character_weapon_loadouts
                     WHERE character_name=? COLLATE NOCASE
                     ORDER BY captured_at DESC,id DESC LIMIT 1",
                    [character],
                    |row| {
                        Ok(json!({
                            "character":character,
                            "capturedAt":row.get::<_,String>(0)?,
                            "primary":row.get::<_,Option<String>>(1)?,
                            "primaryItemId":row.get::<_,Option<i64>>(2)?,
                            "secondary":row.get::<_,Option<String>>(3)?,
                            "secondaryItemId":row.get::<_,Option<i64>>(4)?
                        }))
                    },
                )
                .optional()
                .map_err(|error| error.to_string())?
        } else {
            None
        }
    } else {
        None
    };
    let compound = if wants("compound") {
        normalize_compound(
            settings
                .get("compound_workspace")
                .and_then(Value::as_str)
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_else(|| json!({"projects":[],"templates":[],"activeId":null})),
        )
    } else {
        json!({"projects":[],"templates":[],"activeId":null})
    };

    Ok(
        json!({"settings":settings,"members":members,"loot":loot,"splits":splits,"tracked":tracked,"history":history,
        "items":items,"inventory":inventory,"questCatalog":quest_catalog,"researchCatalog":research_catalog,"spells":spells,"characterProfiles":character_profiles,
        "wts":wts,"aliases":aliases,"mobs":mobs,
        "logs":logs,"imports":imports,"merchant":merchant,"linkedLoot":linked_loot,
        "deathReports":death_reports,"damageEncounters":damage_encounters,
        "damageEncounterCount":damage_encounter_count,
        "damageDistinctMobCount":damage_distinct_mob_count,
        "damageAttackTypes":damage_attack_types,
        "clericHealCalls":cleric_heal_calls,"guildSlowCalls":guild_slow_calls,
        "currentWeaponLoadout":current_weapon_loadout,"compound":compound}),
    )
}

pub fn activity_history_snapshot(database: &Database) -> Result<Value, String> {
    let connection = database.connect().map_err(|error| error.to_string())?;
    let loot = query_values(
        &connection,
        "SELECT h.id,h.happened_at,h.character_name,h.item_name,h.looter_name,h.source_file,
                rv.value_pp,rv.value_basis,COALESCE(rv.sample_count,0),COALESCE(h.item_id,rv.item_id)
         FROM activity_loot_history h
         LEFT JOIN item_name_resolutions ni ON ni.item_name=h.item_name COLLATE NOCASE
         LEFT JOIN resolved_item_values rv ON rv.item_id=COALESCE(h.item_id,ni.item_id)
         ORDER BY h.happened_at DESC,h.id DESC",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "character":row.get::<_,String>(2)?,"itemName":row.get::<_,String>(3)?,
                "looterName":row.get::<_,String>(4)?,"sourceFile":row.get::<_,String>(5)?,
                "valuePp":row.get::<_,Option<i64>>(6)?,"valueBasis":row.get::<_,Option<String>>(7)?,
                "valueSamples":row.get::<_,i64>(8)?,"itemId":row.get::<_,Option<i64>>(9)?
            }))
        },
    )?;
    let mobs = query_values(
        &connection,
        "SELECT id,happened_at,character_name,mob_name,killer_name,source_file
         FROM activity_mob_history ORDER BY happened_at DESC,id DESC",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "character":row.get::<_,String>(2)?,"mobName":row.get::<_,String>(3)?,
                "killerName":row.get::<_,Option<String>>(4)?,"sourceFile":row.get::<_,String>(5)?
            }))
        },
    )?;
    let offers = query_values(
        &connection,
        "SELECT h.id,h.happened_at,h.character_name,h.offerer_name,h.item_name,h.source_file,
                rv.value_pp,rv.value_basis,COALESCE(rv.sample_count,0),COALESCE(h.item_id,rv.item_id)
         FROM activity_offer_history h
         LEFT JOIN item_name_resolutions ni ON ni.item_name=h.item_name COLLATE NOCASE
         LEFT JOIN resolved_item_values rv ON rv.item_id=COALESCE(h.item_id,ni.item_id)
         ORDER BY h.happened_at DESC,h.id DESC",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "character":row.get::<_,String>(2)?,"offererName":row.get::<_,String>(3)?,
                "itemName":row.get::<_,String>(4)?,"sourceFile":row.get::<_,String>(5)?,
                "valuePp":row.get::<_,Option<i64>>(6)?,"valueBasis":row.get::<_,Option<String>>(7)?,
                "valueSamples":row.get::<_,i64>(8)?,"itemId":row.get::<_,Option<i64>>(9)?
            }))
        },
    )?;
    let levels = query_values(
        &connection,
        "SELECT id,happened_at,character_name,level,direction,source_file
         FROM activity_level_history ORDER BY happened_at DESC,id DESC",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "character":row.get::<_,String>(2)?,"level":row.get::<_,i64>(3)?,
                "direction":row.get::<_,String>(4)?,"sourceFile":row.get::<_,String>(5)?
            }))
        },
    )?;
    Ok(json!({"loot":loot,"mobs":mobs,"offers":offers,"levels":levels}))
}

pub fn death_report_details(database: &Database, id: i64) -> Result<Value, String> {
    let connection = database.connect().map_err(|error| error.to_string())?;
    let report = connection
        .query_row(
            "SELECT id,happened_at,character_name,killer_name,raw_line,source_file,source_offset
             FROM death_reports WHERE id=?",
            [id],
            |row| {
                Ok(json!({
                    "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                    "character":row.get::<_,String>(2)?,"killerName":row.get::<_,String>(3)?,
                    "rawLine":row.get::<_,String>(4)?,"sourceFile":row.get::<_,String>(5)?,
                    "sourceOffset":row.get::<_,i64>(6)?
                }))
            },
        )
        .optional()
        .map_err(err)?
        .ok_or("Death report was not found")?;
    let entries = {
        let mut statement = connection
            .prepare(
                "SELECT sequence_number,raw_line FROM death_report_entries
                 WHERE death_report_id=? ORDER BY sequence_number",
            )
            .map_err(err)?;
        let rows = statement
            .query_map([id], |row| {
                Ok(json!({
                    "sequenceNumber":row.get::<_,i64>(0)?,
                    "rawLine":row.get::<_,String>(1)?
                }))
            })
            .map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)?
    };
    let mut value = report;
    value
        .as_object_mut()
        .expect("death report query returns an object")
        .insert("entries".into(), Value::Array(entries));
    Ok(value)
}

pub fn damage_encounter_details(database: &Database, id: i64) -> Result<Value, String> {
    let connection = database.connect().map_err(|error| error.to_string())?;
    let encounter = connection
        .query_row(
            "SELECT e.id,e.character_name,e.mob_name,e.started_at,e.ended_at,e.last_damage_at,
                    e.total_damage,e.melee_damage,e.spell_damage,e.hit_count,e.max_hit,e.outcome,e.source_file,
                    (SELECT GROUP_CONCAT(name,char(31)) FROM (
                        SELECT w.primary_weapon_name AS name
                        FROM damage_events de JOIN character_weapon_loadouts w ON w.id=de.weapon_loadout_id
                        WHERE de.encounter_id=e.id AND COALESCE(w.primary_weapon_name,'')<>''
                        UNION
                        SELECT w.secondary_weapon_name AS name
                        FROM damage_events de JOIN character_weapon_loadouts w ON w.id=de.weapon_loadout_id
                        WHERE de.encounter_id=e.id AND COALESCE(w.secondary_weapon_name,'')<>''
                    )),
                    (SELECT json_group_array(json_object(
                                        'name',attacker_name,'totalDamage',total_damage,'hitCount',hit_count,
                                        'firstDamageAt',first_damage_at,'lastDamageAt',last_damage_at
                                    )) FROM (
                                        SELECT attacker_name,total_damage,hit_count,first_damage_at,last_damage_at
                    FROM damage_participant_summaries WHERE encounter_id=e.id
                    UNION ALL
                    SELECT COALESCE(NULLIF(de.attacker_name,''),'Unknown'),SUM(de.damage),COUNT(*),MIN(de.happened_at),MAX(de.happened_at)
                    FROM damage_events de
                    WHERE de.encounter_id=e.id AND NOT EXISTS(SELECT 1 FROM damage_participant_summaries WHERE encounter_id=e.id)
                    GROUP BY COALESCE(NULLIF(de.attacker_name,''),'Unknown') COLLATE NOCASE
                    ORDER BY total_damage DESC,attacker_name COLLATE NOCASE
                                    )),
                    COALESCE((SELECT SUM(damage) FROM damage_received_events WHERE encounter_id=e.id),0),
                    COALESCE((SELECT COUNT(*) FROM damage_received_events WHERE encounter_id=e.id),0),
                    COALESCE((SELECT MAX(damage) FROM damage_received_events WHERE encounter_id=e.id),0),
                    (SELECT json_group_array(json_object(
                                        'name',target_name,'totalDamage',total_damage,'hitCount',hit_count,
                                        'maxHit',max_hit,'firstDamageAt',first_damage_at,'lastDamageAt',last_damage_at
                                    )) FROM (
                                        SELECT target_name,total_damage,hit_count,max_hit,first_damage_at,last_damage_at
                    FROM damage_target_summaries WHERE encounter_id=e.id
                    UNION ALL
                    SELECT target_name,SUM(damage),COUNT(*),MAX(damage),MIN(happened_at),MAX(happened_at)
                    FROM damage_received_events
                    WHERE encounter_id=e.id AND NOT EXISTS(SELECT 1 FROM damage_target_summaries WHERE encounter_id=e.id)
                    GROUP BY target_name COLLATE NOCASE
                    ORDER BY total_damage DESC,target_name COLLATE NOCASE
                                    )),e.is_protected,e.protected_at
             FROM damage_encounters e WHERE e.id=?",
            [id],
            |row| {
                Ok(json!({
                    "id":row.get::<_,i64>(0)?,"character":row.get::<_,String>(1)?,
                    "mobName":row.get::<_,String>(2)?,"startedAt":row.get::<_,String>(3)?,
                    "endedAt":row.get::<_,Option<String>>(4)?,"lastDamageAt":row.get::<_,String>(5)?,
                    "totalDamage":row.get::<_,i64>(6)?,"meleeDamage":row.get::<_,i64>(7)?,
                    "spellDamage":row.get::<_,i64>(8)?,"hitCount":row.get::<_,i64>(9)?,
                    "maxHit":row.get::<_,i64>(10)?,"outcome":row.get::<_,String>(11)?,
                    "sourceFile":row.get::<_,String>(12)?,
                    "weapons":names(row.get::<_,Option<String>>(13)?),
                    "players":row.get::<_,Option<String>>(14)?
                        .and_then(|value|serde_json::from_str::<Value>(&value).ok())
                        .unwrap_or_else(||json!([])),
                "incomingDamage":row.get::<_,i64>(15)?,
                "incomingHitCount":row.get::<_,i64>(16)?,
                "incomingMaxHit":row.get::<_,i64>(17)?,
                "damageTargets":row.get::<_,Option<String>>(18)?
                    .and_then(|value|serde_json::from_str::<Value>(&value).ok())
                    .unwrap_or_else(||json!([])),
                "isProtected":row.get::<_,bool>(19)?,
                "protectedAt":row.get::<_,Option<String>>(20)?
                }))
            },
        )
        .optional()
        .map_err(err)?
        .ok_or("Damage encounter was not found")?;
    let events = {
        let mut statement = connection
            .prepare(
                "SELECT e.id,e.happened_at,e.damage_type,e.attack_kind,e.damage,
                        w.primary_weapon_name,w.primary_item_id,
                        w.secondary_weapon_name,w.secondary_item_id,
                        COALESCE(e.attacker_name,encounter.character_name,'Unknown'),
                        CASE
                            WHEN e.source_file LIKE 'dot://%' THEN 'dot'
                            WHEN e.source_file LIKE 'proc://%' OR e.id IN (SELECT damage_event_id FROM proc_occurrences WHERE encounter_id=?1 AND damage_event_id IS NOT NULL) THEN 'proc'
                            ELSE 'explicit'
                        END
                 FROM damage_events e
                 LEFT JOIN character_weapon_loadouts w ON w.id=e.weapon_loadout_id
                 LEFT JOIN damage_encounters encounter ON encounter.id=e.encounter_id
                 WHERE e.encounter_id=?1 ORDER BY e.happened_at,e.id",
            )
            .map_err(err)?;
        let rows = statement
            .query_map([id], |row| {
                Ok(json!({
                    "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                    "damageType":row.get::<_,String>(2)?,"attack":row.get::<_,String>(3)?,
                    "damage":row.get::<_,i64>(4)?,
                    "primaryWeapon":row.get::<_,Option<String>>(5)?,
                    "primaryItemId":row.get::<_,Option<i64>>(6)?,
                    "secondaryWeapon":row.get::<_,Option<String>>(7)?,
                    "secondaryItemId":row.get::<_,Option<i64>>(8)?,
                    "attacker":row.get::<_,String>(9)?,
                    "source":row.get::<_,String>(10)?
                }))
            })
            .map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)?
    };
    let incoming_events = {
        let mut statement = connection
            .prepare(
                "SELECT id,happened_at,attacker_name,target_name,attack_kind,damage
                 FROM damage_received_events
                 WHERE encounter_id=? ORDER BY happened_at,id",
            )
            .map_err(err)?;
        let rows = statement
            .query_map([id], |row| {
                Ok(json!({
                    "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                    "attacker":row.get::<_,String>(2)?,"target":row.get::<_,String>(3)?,
                    "attack":row.get::<_,String>(4)?,"damage":row.get::<_,i64>(5)?
                }))
            })
            .map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)?
    };
    let mut enriched = vec![encounter];
    attach_active_dots(&connection, &mut enriched)?;
    attach_spell_metrics(&connection, &mut enriched)?;
    attach_recent_damage(&connection, &mut enriched)?;
    attach_tracked_spells(&connection, &mut enriched)?;
    let mut value = enriched.pop().expect("encounter remains available");
    let root = value
        .as_object_mut()
        .expect("damage encounter query returns an object");
    root.insert("events".into(), Value::Array(events));
    root.insert("incomingEvents".into(), Value::Array(incoming_events));
    Ok(value)
}

pub fn damage_encounter_telemetry(database: &Database, id: i64) -> Result<Value, String> {
    let connection = database.connect().map_err(|error| error.to_string())?;
    let mut statement = connection
        .prepare(
            "SELECT e.id,e.happened_at,e.damage_type,e.attack_kind,e.damage,
                    w.primary_weapon_name,w.primary_item_id,
                    w.secondary_weapon_name,w.secondary_item_id,
                    COALESCE(e.attacker_name,encounter.character_name,'Unknown'),
                    CASE
                        WHEN e.source_file LIKE 'dot://%' THEN 'dot'
                        WHEN e.source_file LIKE 'proc://%' OR e.id IN (SELECT damage_event_id FROM proc_occurrences WHERE encounter_id=?1 AND damage_event_id IS NOT NULL) THEN 'proc'
                        ELSE 'explicit'
                    END
             FROM damage_events e
             LEFT JOIN character_weapon_loadouts w ON w.id=e.weapon_loadout_id
             LEFT JOIN damage_encounters encounter ON encounter.id=e.encounter_id
             WHERE e.encounter_id=?1
               AND e.happened_at>=datetime(encounter.last_damage_at,'-35 seconds')
             ORDER BY e.happened_at,e.id",
        )
        .map_err(err)?;
    let rows = statement
        .query_map([id], |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "damageType":row.get::<_,String>(2)?,"attack":row.get::<_,String>(3)?,
                "damage":row.get::<_,i64>(4)?,
                "primaryWeapon":row.get::<_,Option<String>>(5)?,
                "primaryItemId":row.get::<_,Option<i64>>(6)?,
                "secondaryWeapon":row.get::<_,Option<String>>(7)?,
                "secondaryItemId":row.get::<_,Option<i64>>(8)?,
                "attacker":row.get::<_,String>(9)?,
                "source":row.get::<_,String>(10)?
            }))
        })
        .map_err(err)?;
    rows.collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
        .map_err(err)
}

#[cfg(test)]
pub fn global_combat_snapshot(database: &Database) -> Result<Value, String> {
    global_combat_snapshot_mode(database, true)
}

pub fn global_combat_snapshot_mode(
    database: &Database,
    full_combat: bool,
) -> Result<Value, String> {
    global_combat_snapshot_with_model(database, full_combat, None)
}

pub(super) fn global_combat_snapshot_with_model(
    database: &Database,
    full_combat: bool,
    model: Option<&LiveCombatModel>,
) -> Result<Value, String> {
    // Full fight surfaces include the primary DPS/total-damage bars; grant
    // them the same priority as the focused graphs. The compact workspace
    // strip is not a reason to slow the ingestion writer.
    let _chart_read = if full_combat {
        database.begin_chart_read()
    } else {
        None
    };
    let mut database_connection = database.connect().map_err(|error| error.to_string())?;
    // The bars, active spell totals and short-window DPS must describe one
    // committed combat snapshot even when the watcher commits between queries.
    let connection = database_connection.transaction().map_err(err)?;
    let eq_time = eq_time::snapshot(&connection)?;
    let active_character = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='active_character'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let theme = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='theme'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let preferred_target_character = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='damage_target_character'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let preferred_target_encounter_id = connection
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM app_settings WHERE key='damage_target_encounter_id'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    // Select the eight visible encounter IDs before touching any event rows.
    // Each branch can stop at eight entries in its existing ordered index.
    let mut encounters=query_values(&connection,
        "WITH candidates AS (
            SELECT id,last_damage_at FROM (
                SELECT id,last_damage_at FROM damage_encounters WHERE outcome='active'
                ORDER BY last_damage_at DESC,id DESC LIMIT 8
            )
            UNION
            SELECT id,last_damage_at FROM (
                SELECT id,last_damage_at FROM damage_encounters
                WHERE last_damage_at>=datetime('now','localtime','-45 seconds')
                ORDER BY last_damage_at DESC,id DESC LIMIT 8
            )
         ), chosen AS MATERIALIZED (
            SELECT id FROM candidates ORDER BY last_damage_at DESC,id DESC LIMIT 8
         )
         SELECT e.id,e.character_name,e.mob_name,e.started_at,e.ended_at,e.last_damage_at,
                e.total_damage,e.melee_damage,e.spell_damage,e.hit_count,e.max_hit,e.outcome,e.source_file,
                NULL,
                CASE WHEN EXISTS(SELECT 1 FROM damage_participant_summaries WHERE encounter_id=e.id) THEN
                    (SELECT json_group_array(json_object('name',attacker_name,'totalDamage',total_damage,'hitCount',hit_count,'firstDamageAt',first_damage_at,'lastDamageAt',last_damage_at))
                     FROM (SELECT attacker_name,total_damage,hit_count,first_damage_at,last_damage_at
                           FROM damage_participant_summaries WHERE encounter_id=e.id ORDER BY total_damage DESC))
                ELSE
                    (SELECT json_group_array(json_object('name',attacker_name,'totalDamage',total_damage,'hitCount',hit_count,'firstDamageAt',first_damage_at,'lastDamageAt',last_damage_at))
                     FROM (SELECT COALESCE(NULLIF(attacker_name,''),'Unknown') AS attacker_name,SUM(damage) AS total_damage,COUNT(*) AS hit_count,MIN(happened_at) AS first_damage_at,MAX(happened_at) AS last_damage_at
                           FROM damage_events WHERE encounter_id=e.id GROUP BY damage_events.attacker_name COLLATE NOCASE ORDER BY total_damage DESC))
                END,
                (SELECT json_object('damage',COALESCE(SUM(damage),0),'hits',COUNT(*),'maxHit',COALESCE(MAX(damage),0))
                 FROM damage_received_events WHERE encounter_id=e.id),
                CASE WHEN EXISTS(SELECT 1 FROM damage_target_summaries WHERE encounter_id=e.id) THEN
                (SELECT json_group_array(json_object(
                    'name',target_name,'totalDamage',total_damage,'hitCount',hit_count,
                    'maxHit',max_hit,'firstDamageAt',first_damage_at,'lastDamageAt',last_damage_at
                )) FROM (
                    SELECT target_name,total_damage,hit_count,max_hit,first_damage_at,last_damage_at
                    FROM damage_target_summaries WHERE encounter_id=e.id
                    ORDER BY total_damage DESC,target_name COLLATE NOCASE
                )) ELSE
                (SELECT json_group_array(json_object(
                    'name',target_name,'totalDamage',total_damage,'hitCount',hit_count,
                    'maxHit',max_hit,'firstDamageAt',first_damage_at,'lastDamageAt',last_damage_at
                )) FROM (
                    SELECT target_name,SUM(damage) AS total_damage,COUNT(*) AS hit_count,MAX(damage) AS max_hit,MIN(happened_at) AS first_damage_at,MAX(happened_at) AS last_damage_at
                    FROM damage_received_events
                    WHERE encounter_id=e.id
                    GROUP BY target_name COLLATE NOCASE
                    ORDER BY total_damage DESC,target_name COLLATE NOCASE
                )) END
         FROM chosen JOIN damage_encounters e ON e.id=chosen.id
         ORDER BY e.last_damage_at DESC,e.id DESC",
        |row|{
            let incoming:Value=serde_json::from_str(&row.get::<_,String>(15)?).unwrap_or_else(|_|json!({}));
            Ok(json!({"id":row.get::<_,i64>(0)?,"character":row.get::<_,String>(1)?,"mobName":row.get::<_,String>(2)?,
            "startedAt":row.get::<_,String>(3)?,"endedAt":row.get::<_,Option<String>>(4)?,"lastDamageAt":row.get::<_,String>(5)?,
            "totalDamage":row.get::<_,i64>(6)?,"meleeDamage":row.get::<_,i64>(7)?,"spellDamage":row.get::<_,i64>(8)?,
            "hitCount":row.get::<_,i64>(9)?,"maxHit":row.get::<_,i64>(10)?,"outcome":row.get::<_,String>(11)?,
            "sourceFile":row.get::<_,String>(12)?,"weapons":names(row.get::<_,Option<String>>(13)?),
            "players":row.get::<_,Option<String>>(14)?.and_then(|v|serde_json::from_str::<Value>(&v).ok()).unwrap_or_else(||json!([])),
            "incomingDamage":incoming["damage"].as_i64().unwrap_or_default(),"incomingHitCount":incoming["hits"].as_i64().unwrap_or_default(),
            "incomingMaxHit":incoming["maxHit"].as_i64().unwrap_or_default(),"damageTargets":row.get::<_,Option<String>>(16)?.and_then(|v|serde_json::from_str::<Value>(&v).ok()).unwrap_or_else(||json!([])) }))
        })?;
    // The cross-page fight strip uses only encounter totals, participant
    // clocks, weapons and incoming damage. It must not rescan the recent DPS
    // window or load spell/CH detail when no combat surface requested them.
    let cutoff: String = connection
        .query_row(
            "SELECT datetime('now','localtime','-12 seconds')",
            [],
            |row| row.get(0),
        )
        .map_err(err)?;
    let mut cached_recent = HashMap::new();
    for encounter in &mut encounters {
        let id = encounter["id"].as_i64().unwrap_or_default();
        let projection = model.filter(|model| model.enabled()).and_then(|model| {
            model
                .global_projection(&connection, id, &cutoff, full_combat)
                .unwrap_or_else(|error| {
                    tracing::debug!(%error,"live summary cache fallback");
                    None
                })
        });
        let loadouts = projection
            .as_ref()
            .map(|projection| projection.loadouts.as_slice());
        // Scheduling hint only: clients may use the faster cadence while
        // this active encounter is served by its bounded committed cache.
        encounter["liveChartCached"] = json!(projection.is_some());
        encounter["weapons"] = json!(load_encounter_weapons(&connection, id, loadouts)?);
        if let Some(recent) = projection.and_then(|projection| projection.recent) {
            cached_recent.insert(id, recent);
        }
    }
    if full_combat {
        attach_active_dots(&connection, &mut encounters)?;
        attach_spell_metrics(&connection, &mut encounters)?;
        attach_recent_damage_with_cache(
            &connection,
            &mut encounters,
            cached_recent,
            Some(&cutoff),
        )?;
        attach_tracked_spells(&connection, &mut encounters)?;
    }
    let cleric_heal_calls = query_values_if(
        full_combat,
        &connection,
        "SELECT id,happened_at,character_name,cleric_name,call_number,target_name,
                channel,message,source_file
         FROM cleric_heal_calls
         WHERE LOWER(channel)='guild'
         ORDER BY happened_at DESC,id DESC LIMIT 100",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "character":row.get::<_,String>(2)?,"clericName":row.get::<_,String>(3)?,
                "callNumber":row.get::<_,i64>(4)?,"targetName":row.get::<_,Option<String>>(5)?,
                "channel":row.get::<_,String>(6)?,"message":row.get::<_,String>(7)?,
                "sourceFile":row.get::<_,String>(8)?
            }))
        },
    )?;
    let guild_slow_calls = query_values_if(
        full_combat,
        &connection,
        "SELECT id,happened_at,character_name,speaker_name,mob_name,message,source_file
         FROM guild_slow_calls
         ORDER BY happened_at DESC,id DESC LIMIT 100",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,"happenedAt":row.get::<_,String>(1)?,
                "character":row.get::<_,String>(2)?,"speakerName":row.get::<_,String>(3)?,
                "mobName":row.get::<_,String>(4)?,"message":row.get::<_,String>(5)?,
                "sourceFile":row.get::<_,String>(6)?
            }))
        },
    )?;
    let loadout=active_character.as_deref().filter(|value|!value.is_empty()).and_then(|character|
        connection.query_row("SELECT captured_at,primary_weapon_name,primary_item_id,secondary_weapon_name,secondary_item_id FROM character_weapon_loadouts WHERE character_name=? COLLATE NOCASE ORDER BY captured_at DESC,id DESC LIMIT 1",
            [character],|row|Ok(json!({"character":character,"capturedAt":row.get::<_,String>(0)?,"primary":row.get::<_,Option<String>>(1)?,"primaryItemId":row.get::<_,Option<i64>>(2)?,"secondary":row.get::<_,Option<String>>(3)?,"secondaryItemId":row.get::<_,Option<i64>>(4)?}))).optional().ok().flatten());
    let members = query_values(
        &connection,
        "SELECT known_members.id,known_members.name,current_group.member_id IS NOT NULL
         FROM known_members
         LEFT JOIN current_group ON current_group.member_id=known_members.id
         ORDER BY current_group.member_id IS NULL,known_members.name COLLATE NOCASE",
        |row| {
            Ok(json!({
                "id":row.get::<_,i64>(0)?,
                "name":row.get::<_,String>(1)?,
                "active":row.get::<_,bool>(2)?
            }))
        },
    )?;
    let snapshot = json!({"theme":theme,"activeCharacter":active_character,"preferredTargetCharacter":preferred_target_character,"preferredTargetEncounterId":preferred_target_encounter_id,"currentWeaponLoadout":loadout,"eqTime":eq_time,"members":members,"damageEncounters":encounters,"clericHealCalls":cleric_heal_calls,"guildSlowCalls":guild_slow_calls,"tasks":[]});
    connection.commit().map_err(err)?;
    Ok(snapshot)
}

/// A compact subscriber can share a full meter's cached database read without
/// also serializing its spell/activity/DPS detail into another window. The
/// cached value remains intact for the full consumer.
pub(super) fn compact_combat_projection(snapshot: &Value) -> Value {
    let Some(root) = snapshot.as_object() else {
        return snapshot.clone();
    };
    let mut encounters = Vec::new();
    if let Some(rows) = snapshot["damageEncounters"].as_array() {
        for row in rows {
            let Some(fields) = row.as_object() else {
                encounters.push(row.clone());
                continue;
            };
            let mut projected = Map::new();
            for (key, value) in fields {
                match key.as_str() {
                    "activeDots" | "spellMetrics" | "procCount" | "directProcDamage"
                    | "dotDamage" | "procDotDamage" | "totalProcDamage" | "trackedSpells" => {}
                    "players" => {
                        let mut players = value.clone();
                        if let Some(players) = players.as_array_mut() {
                            for player in players {
                                if let Some(fields) = player.as_object_mut() {
                                    fields.remove("recentDamage12");
                                }
                            }
                        }
                        projected.insert(key.clone(), players);
                    }
                    _ => {
                        projected.insert(key.clone(), value.clone());
                    }
                }
            }
            encounters.push(Value::Object(projected));
        }
    }
    let mut compact = Map::new();
    for (key, value) in root {
        if !matches!(
            key.as_str(),
            "damageEncounters" | "clericHealCalls" | "guildSlowCalls"
        ) {
            compact.insert(key.clone(), value.clone());
        }
    }
    compact.insert("damageEncounters".into(), Value::Array(encounters));
    compact.insert("clericHealCalls".into(), json!([]));
    compact.insert("guildSlowCalls".into(), json!([]));
    Value::Object(compact)
}

pub fn page_snapshot(database: &Database, page: &str) -> Result<Value, String> {
    snapshot_selected(database, Some(page))
}

fn normalize_compound(mut workspace: Value) -> Value {
    if !workspace.is_object() {
        return json!({"projects":[],"templates":[],"activeId":null});
    }
    let root = workspace.as_object_mut().expect("object checked above");
    root.entry("projects").or_insert_with(|| json!([]));
    root.entry("templates").or_insert_with(|| json!([]));
    root.entry("activeId").or_insert(Value::Null);

    if let Some(projects) = root.get_mut("projects").and_then(Value::as_array_mut) {
        for project in projects {
            let Some(project) = project.as_object_mut() else {
                continue;
            };
            project.entry("templates").or_insert_with(|| json!([]));
            project.entry("note").or_insert_with(|| json!(""));
            if let Some(components) = project.get_mut("components").and_then(Value::as_array_mut) {
                for component in components {
                    if component.is_string() {
                        let name = component.as_str().unwrap_or_default().to_owned();
                        *component =
                            json!({"itemName":name,"required":1,"received":0,"contributors":[]});
                    }
                    let Some(component) = component.as_object_mut() else {
                        continue;
                    };
                    if !component.contains_key("itemName") {
                        let name = component.get("name").cloned().unwrap_or_else(|| json!(""));
                        component.insert("itemName".into(), name);
                    }
                    if !component.contains_key("contributors") {
                        let owners = component
                            .get("owners")
                            .cloned()
                            .unwrap_or_else(|| json!([]));
                        component.insert("contributors".into(), owners);
                    }
                    component.entry("required").or_insert_with(|| json!(1));
                    component.entry("received").or_insert_with(|| json!(0));
                }
            } else {
                project.insert("components".into(), json!([]));
            }
        }
    } else {
        root.insert("projects".into(), json!([]));
    }

    if let Some(templates) = root.get_mut("templates").and_then(Value::as_array_mut) {
        for template in templates {
            let Some(template) = template.as_object_mut() else {
                continue;
            };
            if let Some(components) = template.get_mut("components").and_then(Value::as_array_mut) {
                for component in components {
                    if component.is_string() {
                        let name = component.as_str().unwrap_or_default().to_owned();
                        *component = json!({"itemName":name,"required":1,"valuePp":0});
                    }
                    let Some(component) = component.as_object_mut() else {
                        continue;
                    };
                    if !component.contains_key("itemName") {
                        let name = component.get("name").cloned().unwrap_or_else(|| json!(""));
                        component.insert("itemName".into(), name);
                    }
                    if !component.contains_key("valuePp") {
                        let value = component.get("value").cloned().unwrap_or_else(|| json!(0));
                        component.insert("valuePp".into(), value);
                    }
                    component.entry("required").or_insert_with(|| json!(1));
                }
            }
        }
    }
    workspace
}

fn existing_master_item_id(connection: &rusqlite::Connection, value: &Value) -> Option<i64> {
    let id = value.as_i64()?;
    connection
        .query_row(
            "SELECT item_id FROM master_items WHERE item_id=?",
            [id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
}

fn sync_compound_snapshot(
    connection: &rusqlite::Connection,
    workspace: &Value,
) -> Result<(), String> {
    let normalized = normalize_compound(workspace.clone());
    let raw = serde_json::to_string(&normalized).map_err(|error| error.to_string())?;
    let active_id = normalized.get("activeId").and_then(Value::as_str);
    let inserted=connection.execute(
        "INSERT OR IGNORE INTO compound_workspace_snapshots(source_json,active_project_id) VALUES(?,?)",
        params![raw,active_id],
    ).map_err(err)?;
    if inserted == 0 {
        return Ok(());
    }
    let snapshot_id = connection.last_insert_rowid();
    if let Some(projects) = normalized.get("projects").and_then(Value::as_array) {
        for (project_order, project) in projects.iter().enumerate() {
            let project_id = project.get("id").and_then(Value::as_str).unwrap_or("");
            let name = project.get("name").and_then(Value::as_str).unwrap_or("");
            if project_id.is_empty() || name.is_empty() {
                continue;
            }
            let item_id = existing_master_item_id(connection, &project["itemId"]);
            connection.execute(
                "INSERT INTO compound_workspace_projects(snapshot_id,project_id,item_id,item_name,note,status,sort_order) VALUES(?,?,?,?,?,?,?)",
                params![snapshot_id,project_id,item_id,name,project.get("note").and_then(Value::as_str).unwrap_or(""),project.get("status").and_then(Value::as_str).unwrap_or("building"),project_order as i64],
            ).map_err(err)?;
            if let Some(templates) = project.get("templates").and_then(Value::as_array) {
                for (order, template) in templates.iter().filter_map(Value::as_str).enumerate() {
                    connection.execute(
                        "INSERT OR IGNORE INTO compound_workspace_project_templates(snapshot_id,project_id,template_name,sort_order) VALUES(?,?,?,?)",
                        params![snapshot_id,project_id,template,order as i64],
                    ).map_err(err)?;
                }
            }
            if let Some(components) = project.get("components").and_then(Value::as_array) {
                for (order, component) in components.iter().enumerate() {
                    let component_id = component
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{project_id}:{order}"));
                    let item_name = component
                        .get("itemName")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if item_name.is_empty() {
                        continue;
                    }
                    let component_item_id =
                        existing_master_item_id(connection, &component["itemId"]);
                    connection.execute(
                        "INSERT INTO compound_workspace_components(snapshot_id,project_id,component_id,item_id,item_name,required_count,received_count,unit_value_pp,source_kind,source_reference,note,sort_order) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
                        params![snapshot_id,project_id,component_id,component_item_id,item_name,component.get("required").and_then(Value::as_i64).unwrap_or(1),component.get("received").and_then(Value::as_i64).unwrap_or(0),component.get("valuePp").and_then(Value::as_i64).unwrap_or(0),component.get("source").and_then(Value::as_str).unwrap_or("personal"),component.get("sourceRef").and_then(Value::as_str),component.get("note").and_then(Value::as_str).unwrap_or(""),order as i64],
                    ).map_err(err)?;
                    if let Some(contributors) =
                        component.get("contributors").and_then(Value::as_array)
                    {
                        for member in contributors.iter().filter_map(Value::as_str) {
                            connection.execute(
                                "INSERT OR IGNORE INTO compound_workspace_contributors(snapshot_id,project_id,component_id,member_name) VALUES(?,?,?,?)",
                                params![snapshot_id,project_id,component_id,member],
                            ).map_err(err)?;
                        }
                    }
                }
            }
        }
    }
    if let Some(templates) = normalized.get("templates").and_then(Value::as_array) {
        for (template_order, template) in templates.iter().enumerate() {
            let template_id = template.get("id").and_then(Value::as_str).unwrap_or("");
            let name = template.get("name").and_then(Value::as_str).unwrap_or("");
            if template_id.is_empty() || name.is_empty() {
                continue;
            }
            let item_id = existing_master_item_id(connection, &template["itemId"]);
            connection.execute(
                "INSERT INTO compound_workspace_templates(snapshot_id,template_id,item_id,name,is_builtin,sort_order) VALUES(?,?,?,?,?,?)",
                params![snapshot_id,template_id,item_id,name,template.get("builtIn").and_then(Value::as_bool).unwrap_or(false),template_order as i64],
            ).map_err(err)?;
            if let Some(components) = template.get("components").and_then(Value::as_array) {
                for (order, component) in components.iter().enumerate() {
                    let item_name = component
                        .get("itemName")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if item_name.is_empty() {
                        continue;
                    }
                    let component_item_id =
                        existing_master_item_id(connection, &component["itemId"]);
                    connection.execute(
                        "INSERT INTO compound_workspace_template_components(snapshot_id,template_id,item_id,item_name,required_count,unit_value_pp,sort_order) VALUES(?,?,?,?,?,?,?)",
                        params![snapshot_id,template_id,component_item_id,item_name,component.get("required").and_then(Value::as_i64).unwrap_or(1),component.get("valuePp").and_then(Value::as_i64).unwrap_or(0),order as i64],
                    ).map_err(err)?;
                }
            }
        }
    }
    Ok(())
}

fn save_compound_workspace(
    connection: &mut rusqlite::Connection,
    workspace: &Value,
) -> Result<(), String> {
    let normalized = normalize_compound(workspace.clone());
    let raw = serde_json::to_string(&normalized).map_err(|error| error.to_string())?;
    let transaction = connection.transaction().map_err(err)?;
    transaction.execute(
        "INSERT INTO app_settings(key,value) VALUES('compound_workspace',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [raw],
    ).map_err(err)?;
    sync_compound_snapshot(&transaction, &normalized)?;
    transaction.commit().map_err(err)?;
    Ok(())
}

fn sell_compound_project(
    connection: &mut rusqlite::Connection,
    payload: &Value,
) -> Result<(), String> {
    let normalized = normalize_compound(
        payload
            .get("workspace")
            .cloned()
            .ok_or("workspace is required")?,
    );
    let allocations = payload
        .get("sourceSplits")
        .and_then(Value::as_array)
        .ok_or("sourceSplits is required")?;
    let project_name = required(payload, "projectName")?;
    let sale_value = integer(payload, "saleValuePp")?;
    let user_note = payload.get("note").and_then(Value::as_str).unwrap_or("");
    let note = if user_note.trim().is_empty() {
        format!("Sold as part of compound project {project_name} ({sale_value} pp total sale)")
    } else {
        format!(
            "Sold as part of compound project {project_name} ({sale_value} pp total sale): {}",
            user_note.trim()
        )
    };
    let raw = serde_json::to_string(&normalized).map_err(|error| error.to_string())?;
    let transaction = connection.transaction().map_err(err)?;
    let mut seen = HashSet::new();
    for allocation in allocations {
        let key = required(allocation, "key")?;
        if !seen.insert(key.clone()) {
            return Err(format!("Duplicate compound source split: {key}"));
        }
        complete_split(
            &transaction,
            &json!({
                "key":key,
                "valuePp":integer(allocation,"valuePp")?,
                "disposition":"sold",
                "note":note,
            }),
        )?;
    }
    transaction.execute(
        "INSERT INTO app_settings(key,value) VALUES('compound_workspace',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [raw],
    ).map_err(err)?;
    sync_compound_snapshot(&transaction, &normalized)?;
    transaction.commit().map_err(err)?;
    Ok(())
}

pub fn sync_normalized_models(database: &Database) -> Result<(), String> {
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    let raw = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='compound_workspace'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(err)?;
    if let Some(raw) = raw {
        let workspace = serde_json::from_str::<Value>(&raw).map_err(|error| error.to_string())?;
        let transaction = connection.transaction().map_err(err)?;
        sync_compound_snapshot(&transaction, &workspace)?;
        transaction.commit().map_err(err)?;
    }
    sync_split_lifecycle_snapshot(&connection)?;
    Ok(())
}
fn sync_split_lifecycle_snapshot(connection: &rusqlite::Connection) -> Result<(), String> {
    let records=query_values(connection,
        "SELECT 'manual:'||s.id,'looted',s.item_id,s.item_name,m.name,s.looter_name,s.looter_name,COALESCE(s.payout_value_pp,0),'',s.added_at,NULL
         FROM manual_split_list_items s LEFT JOIN mobs m ON m.id=s.mob_id
         UNION ALL
         SELECT 'loot:'||s.loot_drop_id,'looted',s.item_id,s.item_name,s.mob_name,s.looter_name,s.looter_name,COALESCE(s.payout_value_pp,0),'',s.added_at,NULL
         FROM split_loot_items s
         UNION ALL
         SELECT 'history:'||h.id,CASE WHEN h.disposition='consumed' THEN 'consumed' WHEN h.payout_status='completed' THEN 'paid' ELSE 'sold_pending' END,h.item_id,h.item_name,h.mob_name,h.looter_name,h.looter_name,h.value_pp,h.note,h.completed_at,h.paid_at
         FROM completed_split_items h ORDER BY 1",
        |row|Ok(json!({"key":row.get::<_,String>(0)?,"phase":row.get::<_,String>(1)?,"itemId":row.get::<_,Option<i64>>(2)?,"itemName":row.get::<_,String>(3)?,"mobName":row.get::<_,Option<String>>(4)?,"lootedBy":row.get::<_,Option<String>>(5)?,"heldBy":row.get::<_,Option<String>>(6)?,"valuePp":row.get::<_,i64>(7)?,"note":row.get::<_,String>(8)?,"happenedAt":row.get::<_,String>(9)?,"paidAt":row.get::<_,Option<String>>(10)?})),
    )?;
    let participants=query_values(connection,
        "SELECT 'manual:'||s.id,m.member_name,NULL FROM manual_split_list_items s JOIN manual_split_list_members m ON m.split_list_item_id=s.id
         UNION ALL
         SELECT 'loot:'||s.loot_drop_id,m.member_name,NULL FROM split_loot_items s JOIN split_loot_members m ON m.split_loot_item_id=s.id
         UNION ALL
         SELECT 'history:'||h.id,m.member_name,p.paid_at FROM completed_split_items h JOIN completed_split_members m ON m.completed_split_item_id=h.id LEFT JOIN completed_split_payouts p ON p.completed_split_item_id=h.id AND p.member_name=m.member_name COLLATE NOCASE
         ORDER BY 1,2 COLLATE NOCASE",
        |row|Ok(json!({"key":row.get::<_,String>(0)?,"name":row.get::<_,String>(1)?,"paidAt":row.get::<_,Option<String>>(2)?})),
    )?;
    let source = json!({"records":records,"participants":participants}).to_string();
    let inserted = connection
        .execute(
            "INSERT OR IGNORE INTO split_lifecycle_snapshots(source_json) VALUES(?)",
            [&source],
        )
        .map_err(err)?;
    if inserted == 0 {
        return Ok(());
    }
    let snapshot_id = connection.last_insert_rowid();
    for record in &records {
        connection.execute(
            "INSERT INTO split_lifecycle_records(snapshot_id,legacy_key,phase,item_id,item_name,mob_name,looted_by,held_or_sold_by,value_pp,note,happened_at,paid_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
            params![snapshot_id,record["key"].as_str(),record["phase"].as_str(),record["itemId"].as_i64(),record["itemName"].as_str(),record["mobName"].as_str(),record["lootedBy"].as_str(),record["heldBy"].as_str(),record["valuePp"].as_i64().unwrap_or(0),record["note"].as_str().unwrap_or(""),record["happenedAt"].as_str(),record["paidAt"].as_str()],
        ).map_err(err)?;
    }
    for participant in &participants {
        connection.execute(
            "INSERT INTO split_lifecycle_participants(snapshot_id,legacy_key,member_name,paid_at) VALUES(?,?,?,?)",
            params![snapshot_id,participant["key"].as_str(),participant["name"].as_str(),participant["paidAt"].as_str()],
        ).map_err(err)?;
    }
    Ok(())
}
fn attach_spell_metrics(
    connection: &rusqlite::Connection,
    encounters: &mut [Value],
) -> Result<(), String> {
    let ids = encounters
        .iter()
        .filter_map(|encounter| encounter.get("id").and_then(Value::as_i64))
        .collect::<Vec<_>>();
    let mut metrics = combat_metrics::load_for_encounters(connection, &ids)?;
    for encounter in encounters {
        let id = encounter
            .get("id")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let value = serde_json::to_value(
            metrics
                .remove(&id)
                .unwrap_or_else(EncounterSpellMetrics::default),
        )
        .map_err(|error| error.to_string())?;
        let root = encounter
            .as_object_mut()
            .ok_or("Damage encounter query returned a non-object")?;
        let value = value
            .as_object()
            .ok_or("Spell metrics did not serialize as an object")?;
        for (key, field) in value {
            if key == "spells" {
                root.insert("spellMetrics".into(), field.clone());
            } else {
                root.insert(key.clone(), field.clone());
            }
        }
    }
    Ok(())
}

fn attach_recent_damage(
    connection: &rusqlite::Connection,
    encounters: &mut [Value],
) -> Result<(), String> {
    attach_recent_damage_with_cache(connection, encounters, HashMap::new(), None)
}

fn load_encounter_weapons(
    connection: &rusqlite::Connection,
    id: i64,
    loadouts: Option<&[i64]>,
) -> Result<Vec<String>, String> {
    let source = if loadouts.is_some() {
        "SELECT value AS weapon_loadout_id FROM json_each(?1)"
    } else {
        "SELECT DISTINCT weapon_loadout_id FROM damage_events WHERE encounter_id=?1 AND weapon_loadout_id IS NOT NULL"
    };
    // Both paths use the existing name ordering and exact distinct semantics.
    let sql = format!("SELECT GROUP_CONCAT(name,char(31)) FROM (
        SELECT DISTINCT CASE slot WHEN 0 THEN w.primary_weapon_name ELSE w.secondary_weapon_name END AS name
        FROM ({source}) l JOIN character_weapon_loadouts w ON w.id=l.weapon_loadout_id
        CROSS JOIN (SELECT 0 AS slot UNION ALL SELECT 1)
        WHERE COALESCE(CASE slot WHEN 0 THEN w.primary_weapon_name ELSE w.secondary_weapon_name END,'')<>'' ORDER BY name)");
    let value: Option<String> = if let Some(loadouts) = loadouts {
        connection.query_row(
            &sql,
            [serde_json::to_string(loadouts).map_err(|error| error.to_string())?],
            |row| row.get(0),
        )
    } else {
        connection.query_row(&sql, [id], |row| row.get(0))
    }
    .map_err(err)?;
    Ok(names(value))
}

fn attach_recent_damage_with_cache(
    connection: &rusqlite::Connection,
    encounters: &mut [Value],
    mut recent: HashMap<i64, HashMap<String, u64>>,
    cutoff: Option<&str>,
) -> Result<(), String> {
    let ids = encounters
        .iter()
        .filter_map(|encounter| encounter.get("id").and_then(Value::as_i64))
        .filter(|id| !recent.contains_key(id))
        .collect::<Vec<_>>();
    recent.extend(if let Some(cutoff) = cutoff {
        combat_metrics::load_recent_damage_for_encounters_at(connection, &ids, cutoff)?
    } else {
        combat_metrics::load_recent_damage_for_encounters(connection, &ids)?
    });
    for encounter in encounters {
        let id = encounter
            .get("id")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let damage = recent.remove(&id).unwrap_or_default();
        if let Some(players) = encounter.get_mut("players").and_then(Value::as_array_mut) {
            for player in players {
                let key = player
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_lowercase();
                player["recentDamage12"] = json!(damage.get(&key).copied().unwrap_or_default());
            }
        }
    }
    Ok(())
}

fn attach_tracked_spells(
    connection: &rusqlite::Connection,
    encounters: &mut [Value],
) -> Result<(), String> {
    let ids = encounters
        .iter()
        .filter_map(|encounter| encounter.get("id").and_then(Value::as_i64))
        .collect::<Vec<_>>();
    let mut activity = combat_metrics::load_activity_for_encounters(connection, &ids)?;
    for encounter in encounters {
        let id = encounter
            .get("id")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        encounter["trackedSpells"] = serde_json::to_value(activity.remove(&id).unwrap_or_default())
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn attach_active_dots(
    connection: &rusqlite::Connection,
    encounters: &mut [Value],
) -> Result<(), String> {
    if encounters.is_empty() {
        return Ok(());
    }
    let mut by_encounter: HashMap<i64, Vec<Value>> = HashMap::new();
    let mut statement = connection
        .prepare(
            "SELECT id,encounter_id,spell_name,target_name,caster_name,attribution_method,
                landed_at,expires_at,damage_per_tick,tick_interval_seconds,total_ticks,
                ticks_applied,inference_enabled,status
         FROM dot_applications WHERE status='active' ORDER BY expires_at,id",
        )
        .map_err(err)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(1)?,
                json!({
                    "id":row.get::<_,i64>(0)?,"spellName":row.get::<_,String>(2)?,
                    "targetName":row.get::<_,String>(3)?,"casterName":row.get::<_,String>(4)?,
                    "attributionMethod":row.get::<_,String>(5)?,"landedAt":row.get::<_,String>(6)?,
                    "expiresAt":row.get::<_,String>(7)?,"damagePerTick":row.get::<_,i64>(8)?,
                    "tickIntervalSeconds":row.get::<_,i64>(9)?,"totalTicks":row.get::<_,i64>(10)?,
                    "ticksApplied":row.get::<_,i64>(11)?,"inferenceEnabled":row.get::<_,bool>(12)?,
                    "status":row.get::<_,String>(13)?
                }),
            ))
        })
        .map_err(err)?;
    for row in rows {
        let (encounter_id, dot) = row.map_err(err)?;
        by_encounter.entry(encounter_id).or_default().push(dot);
    }
    for encounter in encounters {
        let id = encounter
            .get("id")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        encounter["activeDots"] = Value::Array(by_encounter.remove(&id).unwrap_or_default());
    }
    Ok(())
}

fn query_values_if<F>(
    enabled: bool,
    connection: &rusqlite::Connection,
    sql: &str,
    mapper: F,
) -> Result<Vec<Value>, String>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
{
    if enabled {
        query_values(connection, sql, mapper)
    } else {
        Ok(Vec::new())
    }
}
fn query_values<F>(
    connection: &rusqlite::Connection,
    sql: &str,
    mut mapper: F,
) -> Result<Vec<Value>, String>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
{
    let mut statement = connection.prepare(sql).map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| mapper(row))
        .map_err(|error| error.to_string())?;
    rows.map(|row| row.map_err(|error| error.to_string()))
        .collect()
}

pub fn mutate(database: &Database, action: &str, payload: &Value) -> Result<Value, String> {
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    match action {
        "damageTracker.close" => {
            super::combat_metrics::close_encounter(&mut connection, integer(payload, "id")?)?;
        }
        "damageTracker.correctTarget" => {
            let encounter_id = integer(payload, "id")?;
            let mob_name = required(payload, "mobName")?;
            super::combat_metrics::correct_encounter_target(
                &mut connection,
                encounter_id,
                &mob_name,
            )?;
        }
        "damageTracker.target" => {
            let character = required(payload, "character")?;
            let encounter_id = payload.get("id").and_then(Value::as_i64);
            super::combat_metrics::set_preferred_target(&mut connection, &character, encounter_id)?;
        }
        "clericChain.target" => {
            let character = required(payload, "character")?;
            let first_call_id = integer(payload, "firstCallId")?;
            let encounter_id = payload.get("id").and_then(Value::as_i64);
            let manual_name = payload.get("mobName").and_then(Value::as_str);
            super::combat_metrics::set_cleric_chain_target(
                &mut connection,
                &character,
                first_call_id,
                encounter_id,
                manual_name,
            )?;
        }
        "setting.save" => {
            let key = required(payload, "key")?;
            let value = required(payload, "value")?;
            connection.execute("INSERT INTO app_settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key,value]).map_err(err)?;
        }
        "character.profile.save" => {
            let character = required(payload, "character")?;
            let race = required(payload, "race")?;
            let gender = required(payload, "gender")?;
            let class_code = payload
                .get("classCode")
                .and_then(Value::as_str)
                .unwrap_or("");
            const RACES: &[&str] = &[
                "ba", "da", "dw", "el", "er", "gn", "ha", "hi", "ho", "hu", "ik", "og", "tr",
            ];
            const CLASSES: &[&str] = &[
                "", "war", "clr", "pal", "rng", "shd", "dru", "mnk", "brd", "rog", "shm", "nec",
                "wiz", "mag", "enc",
            ];
            if !RACES.contains(&race.as_str()) {
                return Err("Unsupported character race".to_owned());
            }
            if gender != "m" && gender != "f" {
                return Err("Unsupported character gender".to_owned());
            }
            if !CLASSES.contains(&class_code) {
                return Err("Unsupported character class".to_owned());
            }
            connection.execute(
                "INSERT INTO character_profiles(character_name,race_code,gender,class_code,updated_at)
                 VALUES(?1,?2,?3,?4,CURRENT_TIMESTAMP)
                 ON CONFLICT(character_name) DO UPDATE SET
                    race_code=excluded.race_code,
                    gender=excluded.gender,
                    class_code=excluded.class_code,
                    updated_at=CURRENT_TIMESTAMP",
                params![character,race,gender,class_code],
            ).map_err(err)?;
        }
        "character.level.save" => {
            let character = required(payload, "character")?;
            let level = payload.get("level").and_then(Value::as_i64);
            if level.is_some_and(|value| !(1..=255).contains(&value)) {
                return Err("Character level must be between 1 and 255".to_owned());
            }
            connection
                .execute(
                    "INSERT INTO character_profiles(character_name,level_override,updated_at)
                 VALUES(?1,?2,CURRENT_TIMESTAMP)
                 ON CONFLICT(character_name) DO UPDATE SET
                    level_override=excluded.level_override,
                    updated_at=CURRENT_TIMESTAMP",
                    params![character, level],
                )
                .map_err(err)?;
        }
        "member.add" => {
            let name = required(payload, "name")?;
            connection
                .execute(
                    "INSERT INTO known_members(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                    [&name],
                )
                .map_err(err)?;
            if payload
                .get("active")
                .and_then(Value::as_bool)
                .unwrap_or(true)
            {
                connection.execute("INSERT OR IGNORE INTO current_group(member_id) SELECT id FROM known_members WHERE name=? COLLATE NOCASE", [&name]).map_err(err)?;
            }
        }
        "member.active" => {
            let id = integer(payload, "id")?;
            if payload
                .get("active")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                connection
                    .execute(
                        "INSERT OR IGNORE INTO current_group(member_id) VALUES(?)",
                        [id],
                    )
                    .map_err(err)?;
            } else {
                connection
                    .execute("DELETE FROM current_group WHERE member_id=?", [id])
                    .map_err(err)?;
            }
        }
        "member.delete" => {
            connection
                .execute(
                    "DELETE FROM known_members WHERE id=?",
                    [integer(payload, "id")?],
                )
                .map_err(err)?;
        }
        "loot.delete" => {
            for id in integers(payload, "ids") {
                connection
                    .execute("DELETE FROM loot_drops WHERE id=?", [id])
                    .map_err(err)?;
            }
        }
        "loot.save" => save_loot(&mut connection, payload)?,
        "loot.split" => set_loot_split(
            &mut connection,
            integer(payload, "id")?,
            payload
                .get("listed")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        )?,
        "loot.track" => track_loot(&mut connection, integer(payload, "id")?)?,
        "tracked.delete" => {
            for id in integers(payload, "ids") {
                connection
                    .execute("DELETE FROM tracked_loot_items WHERE id=?", [id])
                    .map_err(err)?;
            }
        }
        "linked.delete" => {
            for id in integers(payload, "ids") {
                connection
                    .execute("DELETE FROM linked_loot_items WHERE id=?", [id])
                    .map_err(err)?;
            }
        }
        "linked.clear" => {
            connection
                .execute("DELETE FROM linked_loot_items", [])
                .map_err(err)?;
        }
        "linked.rescan" => return rescan_linked_loot(&connection),
        "split.add" => add_split(&mut connection, payload)?,
        "split.save" => save_split(&mut connection, payload)?,
        "split.delete" => delete_split(&connection, required(payload, "key")?)?,
        "split.complete" => complete_split(&connection, payload)?,
        "split.reconcileSales" => {
            super::split_reconciliation::apply(&mut connection, payload)?;
        }
        "history.save" => save_history(&mut connection, payload)?,
        "history.unsell" => unsell_history(&mut connection, payload)?,
        "history.payout.member.complete" => {
            set_split_member_payout(&connection, payload, true)?;
        }
        "history.payout.member.reopen" => {
            set_split_member_payout(&connection, payload, false)?;
        }
        "history.payout.rows.complete" => {
            complete_split_payout_rows(&mut connection, payload)?;
        }
        "history.delete" => {
            for id in integers(payload, "ids") {
                connection
                    .execute("DELETE FROM completed_split_items WHERE id=?", [id])
                    .map_err(err)?;
            }
        }
        "item.save" => save_item(&mut connection, payload)?,
        "item.delete" => {
            connection.execute("DELETE FROM item_market_values WHERE server='Green' AND transaction_type=0 AND source_item_id=? AND is_manual=1",[integer(payload,"id")?]).map_err(err)?;
            connection
                .execute(
                    "DELETE FROM master_items WHERE item_id=? AND source='manual'",
                    [integer(payload, "id")?],
                )
                .map_err(err)?;
        }
        "aliases.save" => save_aliases(&mut connection, payload)?,
        "compound.save" => {
            save_compound_workspace(
                &mut connection,
                payload.get("workspace").unwrap_or(&json!({})),
            )?;
        }
        "compound.sell" => sell_compound_project(&mut connection, payload)?,
        "wts.save" => save_wts(&mut connection, payload)?,
        "wts.delete" => {
            connection
                .execute(
                    "DELETE FROM wts_groups WHERE id=?",
                    [integer(payload, "id")?],
                )
                .map_err(err)?;
        }
        "merchant.clear" => {
            connection
                .execute("DELETE FROM merchant_messages", [])
                .map_err(err)?;
            connection
                .execute(
                    "DELETE FROM app_settings WHERE key='merchant_last_capture_at'",
                    [],
                )
                .map_err(err)?;
        }
        "merchant.delete" => {
            let kind = optional(payload, "kind");
            let speaker = optional(payload, "speakerName");
            if kind
                .as_deref()
                .is_some_and(|value| !matches!(value, "wts" | "wtb" | "tell"))
            {
                return Err("kind must be wts, wtb, or tell".into());
            }
            match (kind, speaker) {
                (Some(kind), Some(speaker)) => {
                    connection
                        .execute(
                            "DELETE FROM merchant_messages WHERE kind=? AND speaker_name=? COLLATE NOCASE",
                            params![kind, speaker],
                        )
                        .map_err(err)?;
                }
                (Some(kind), None) => {
                    connection
                        .execute("DELETE FROM merchant_messages WHERE kind=?", [kind])
                        .map_err(err)?;
                }
                (None, Some(speaker)) => {
                    connection
                        .execute(
                            "DELETE FROM merchant_messages WHERE speaker_name=? COLLATE NOCASE",
                            [speaker],
                        )
                        .map_err(err)?;
                }
                (None, None) => return Err("kind or speakerName is required".into()),
            }
        }
        "inventory.import" => {
            import_export(&mut connection, Path::new(&required(payload, "path")?))?
        }
        "inventory.importFiles" => {
            let files = payload
                .get("files")
                .and_then(Value::as_array)
                .ok_or("files are required")?;
            if files.is_empty() {
                return Err("Choose at least one export file".into());
            }
            for file in files {
                let name = required(file, "name")?;
                let text = file
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or("file text is required")?;
                import_export_text(
                    &mut connection,
                    &name,
                    text,
                    &format!("Dropped file: {name}"),
                )?;
            }
        }
        _ => return Err(format!("Unknown action: {action}")),
    }
    if matches!(
        action,
        "item.save" | "item.delete" | "inventory.import" | "inventory.importFiles"
    ) {
        Database::refresh_item_values(&connection).map_err(|error| error.to_string())?;
    }
    if matches!(
        action,
        "loot.split"
            | "split.add"
            | "split.save"
            | "split.delete"
            | "split.complete"
            | "split.reconcileSales"
            | "compound.sell"
            | "history.save"
            | "history.unsell"
            | "history.payout.member.complete"
            | "history.payout.member.reopen"
            | "history.payout.rows.complete"
            | "history.delete"
    ) {
        sync_split_lifecycle_snapshot(&connection)?;
    }
    connection
        .execute(
            "INSERT INTO application_logs(level,area,message) VALUES('info','action',?)",
            [action],
        )
        .map_err(err)?;
    Ok(json!({"ok":true}))
}

fn rescan_linked_loot(connection: &rusqlite::Connection) -> Result<Value, String> {
    let path = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='active_log_path'",
            [],
            |row| row.get::<_, String>(0),
        )
        .map_err(|_| "No active log file is available to rescan".to_owned())?;
    let character = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='active_character'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_else(|_| "Unknown".to_owned());
    let file =
        fs::File::open(&path).map_err(|error| format!("Could not open active log: {error}"))?;
    let mut reader = BufReader::new(file);
    let mut line_bytes = Vec::new();
    let mut source_offset = 0_i64;
    let mut found = 0_i64;
    let mut inserted = 0_i64;

    loop {
        line_bytes.clear();
        let read = reader
            .read_until(b'\n', &mut line_bytes)
            .map_err(|error| format!("Could not read active log: {error}"))?;
        if read == 0 {
            break;
        }
        if !line_bytes.ends_with(b"\n") {
            break;
        }
        let text = String::from_utf8_lossy(&line_bytes);
        let line = text.trim_end_matches(['\r', '\n']);
        if let Some(LogEvent::LinkedItems {
            happened_at,
            speaker,
            channel,
            message,
            mut item_names,
        }) = parse_log_event(line, &character)
        {
            item_names = super::runtime::resolve_linked_items(connection, &message, &item_names)?;
            found += item_names.len() as i64;
            for (link_index, item_name) in item_names.iter().enumerate() {
                inserted += connection
                    .execute(
                        "INSERT INTO linked_loot_items(happened_at,channel,speaker_name,item_name,raw_line,source_file,source_offset,link_index)
                         VALUES(?,?,?,?,?,?,?,?)
                         ON CONFLICT(source_file,source_offset,link_index) DO UPDATE SET
                           happened_at=excluded.happened_at,
                           channel=excluded.channel,
                           speaker_name=excluded.speaker_name,
                           item_name=excluded.item_name,
                           raw_line=excluded.raw_line
                         WHERE linked_loot_items.item_name<>excluded.item_name COLLATE NOCASE",
                        params![
                            happened_at.to_string(),
                            channel.as_str(),
                            speaker,
                            item_name,
                            line,
                            path,
                            source_offset,
                            link_index as i64
                        ],
                    )
                    .map_err(err)? as i64;
            }
        }
        source_offset += read as i64;
    }
    connection
        .execute(
            "INSERT INTO application_logs(level,area,message) VALUES('info','linked-loot',?)",
            [format!(
                "Rescanned active log: found {found} linked items, recovered {inserted} missing records"
            )],
        )
        .map_err(err)?;
    Ok(json!({"ok":true,"found":found,"inserted":inserted}))
}

fn save_loot(connection: &mut rusqlite::Connection, payload: &Value) -> Result<(), String> {
    let id = integer(payload, "id")?;
    let item = required(payload, "itemName")?;
    let mob = optional(payload, "mobName");
    let looter = optional(payload, "looterName");
    connection
        .execute(
            "UPDATE loot_drops SET item_name=?,mob_name=?,mob_id=NULL,looter_name=? WHERE id=?",
            params![item, mob, looter, id],
        )
        .map_err(err)?;
    connection
        .execute("DELETE FROM loot_drop_members WHERE loot_drop_id=?", [id])
        .map_err(err)?;
    for name in strings(payload, "attendees") {
        remember(connection, &name)?;
        connection
            .execute(
                "INSERT OR IGNORE INTO loot_drop_members(loot_drop_id,member_name) VALUES(?,?)",
                params![id, name],
            )
            .map_err(err)?;
    }
    Ok(())
}

fn set_loot_split(
    connection: &mut rusqlite::Connection,
    id: i64,
    listed: bool,
) -> Result<(), String> {
    if listed {
        connection.execute("INSERT OR IGNORE INTO split_loot_items(loot_drop_id,item_name,mob_name,looter_name,item_id) SELECT id,item_name,mob_name,looter_name,item_id FROM loot_drops WHERE id=?",[id]).map_err(err)?;
        connection.execute("INSERT OR IGNORE INTO split_loot_members(split_loot_item_id,member_name) SELECT s.id,m.member_name FROM split_loot_items s JOIN loot_drop_members m ON m.loot_drop_id=s.loot_drop_id WHERE s.loot_drop_id=?",[id]).map_err(err)?;
    } else {
        connection
            .execute("DELETE FROM split_loot_items WHERE loot_drop_id=?", [id])
            .map_err(err)?;
    }
    Ok(())
}

fn track_loot(connection: &mut rusqlite::Connection, loot_id: i64) -> Result<(), String> {
    connection.execute(
        "INSERT OR IGNORE INTO tracked_loot_items(source_loot_id,happened_at,item_name,mob_name,looter_name,value_pp,item_id)
         SELECT d.id,d.happened_at,d.item_name,COALESCE(m.name,d.mob_name),d.looter_name,rv.value_pp,COALESCE(d.item_id,ni.item_id)
         FROM loot_drops d LEFT JOIN mobs m ON m.id=d.mob_id
         LEFT JOIN item_name_resolutions ni ON ni.item_name=d.item_name COLLATE NOCASE
         LEFT JOIN resolved_item_values rv ON rv.item_id=COALESCE(d.item_id,ni.item_id)
         WHERE d.id=?",
        [loot_id],
    ).map_err(err)?;
    let tracked_id: Option<i64> = connection
        .query_row(
            "SELECT id FROM tracked_loot_items WHERE source_loot_id=?",
            [loot_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(err)?;
    let Some(tracked_id) = tracked_id else {
        return Err("Loot drop was not found".into());
    };
    connection
        .execute(
            "INSERT OR IGNORE INTO tracked_loot_members(tracked_loot_item_id,member_name)
         SELECT ?,member_name FROM loot_drop_members WHERE loot_drop_id=?",
            params![tracked_id, loot_id],
        )
        .map_err(err)?;
    Ok(())
}

fn add_split(connection: &mut rusqlite::Connection, payload: &Value) -> Result<(), String> {
    let item = required(payload, "itemName")?;
    let mob = optional(payload, "mobName");
    let looter = optional(payload, "looterName");
    let mob_id = if let Some(ref name) = mob {
        connection
            .execute(
                "INSERT INTO mobs(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                [name],
            )
            .map_err(err)?;
        connection
            .query_row(
                "SELECT id FROM mobs WHERE name=? COLLATE NOCASE",
                [name],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map_err(err)?
    } else {
        None
    };
    connection.execute("INSERT INTO manual_split_list_items(item_name,mob_id,looter_name,payout_value_pp) VALUES(?,?,?,?)",params![item,mob_id,looter,payload.get("payoutValuePp").and_then(Value::as_i64).filter(|value| *value > 0)]).map_err(err)?;
    let id = connection.last_insert_rowid();
    for name in strings(payload, "attendees") {
        remember(connection, &name)?;
        connection.execute("INSERT OR IGNORE INTO manual_split_list_members(split_list_item_id,member_name) VALUES(?,?)",params![id,name]).map_err(err)?;
    }
    Ok(())
}

fn save_split(connection: &mut rusqlite::Connection, payload: &Value) -> Result<(), String> {
    let key = required(payload, "key")?;
    let item = required(payload, "itemName")?;
    let mob = optional(payload, "mobName");
    let looter = optional(payload, "looterName");
    let payout = payload
        .get("payoutValuePp")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0);
    if let Some(id) = key
        .strip_prefix("manual:")
        .and_then(|v| v.parse::<i64>().ok())
    {
        connection.execute("UPDATE manual_split_list_items SET item_name=?,mob_id=NULL,looter_name=?,payout_value_pp=? WHERE id=?",params![item,looter,payout,id]).map_err(err)?;
        if let Some(m) = mob {
            connection
                .execute(
                    "INSERT INTO mobs(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                    [&m],
                )
                .map_err(err)?;
            connection.execute("UPDATE manual_split_list_items SET mob_id=(SELECT id FROM mobs WHERE name=? COLLATE NOCASE) WHERE id=?",params![m,id]).map_err(err)?;
        }
        connection
            .execute(
                "DELETE FROM manual_split_list_members WHERE split_list_item_id=?",
                [id],
            )
            .map_err(err)?;
        for n in strings(payload, "attendees") {
            remember(connection, &n)?;
            connection
                .execute(
                    "INSERT OR IGNORE INTO manual_split_list_members VALUES(?,?)",
                    params![id, n],
                )
                .map_err(err)?;
        }
    } else if let Some(id) = key
        .strip_prefix("loot:")
        .and_then(|v| v.parse::<i64>().ok())
    {
        connection.execute("UPDATE split_loot_items SET item_name=?,mob_name=?,looter_name=?,payout_value_pp=? WHERE loot_drop_id=?",params![item,mob,looter,payout,id]).map_err(err)?;
        let split_id: i64 = connection
            .query_row(
                "SELECT id FROM split_loot_items WHERE loot_drop_id=?",
                [id],
                |r| r.get(0),
            )
            .map_err(err)?;
        connection
            .execute(
                "DELETE FROM split_loot_members WHERE split_loot_item_id=?",
                [split_id],
            )
            .map_err(err)?;
        for n in strings(payload, "attendees") {
            remember(connection, &n)?;
            connection
                .execute(
                    "INSERT OR IGNORE INTO split_loot_members VALUES(?,?)",
                    params![split_id, n],
                )
                .map_err(err)?;
        }
    }
    Ok(())
}

fn save_history(connection: &mut rusqlite::Connection, payload: &Value) -> Result<(), String> {
    let id = integer(payload, "id")?;
    let disposition = required(payload, "disposition")?;
    if !matches!(disposition.as_str(), "sold" | "consumed") {
        return Err("disposition must be sold or consumed".into());
    }
    let attendees = payload.get("attendees").map(|_| {
        let mut unique = HashMap::new();
        for name in strings(payload, "attendees") {
            unique.entry(name.to_lowercase()).or_insert(name);
        }
        let mut names = unique.into_values().collect::<Vec<_>>();
        names.sort_by_key(|name| name.to_lowercase());
        names
    });
    if attendees.as_ref().is_some_and(Vec::is_empty) {
        return Err("Choose at least one payout participant".into());
    }

    let transaction = connection.transaction().map_err(err)?;
    let existing_payouts = {
        let mut statement = transaction
            .prepare(
                "SELECT member_name,paid_at FROM completed_split_payouts
                 WHERE completed_split_item_id=?",
            )
            .map_err(err)?;
        let rows = statement
            .query_map([id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(err)?
            .filter_map(Result::ok)
            .collect::<HashMap<_, _>>();
        rows
    };

    let updated = transaction
        .execute(
            "UPDATE completed_split_items SET disposition=?,value_pp=?,note=? WHERE id=?",
            params![
                disposition,
                integer(payload, "valuePp")?,
                payload.get("note").and_then(Value::as_str).unwrap_or(""),
                id
            ],
        )
        .map_err(err)?;
    if updated == 0 {
        return Err("Sale record was not found".into());
    }

    if let Some(attendees) = attendees {
        transaction
            .execute(
                "DELETE FROM completed_split_members WHERE completed_split_item_id=?",
                [id],
            )
            .map_err(err)?;
        transaction
            .execute(
                "DELETE FROM completed_split_payouts WHERE completed_split_item_id=?",
                [id],
            )
            .map_err(err)?;
        for name in attendees {
            remember(&transaction, &name)?;
            transaction
                .execute(
                    "INSERT INTO completed_split_members(completed_split_item_id,member_name)
                     VALUES(?,?)",
                    params![id, name],
                )
                .map_err(err)?;
            if disposition == "sold" {
                if let Some((_, paid_at)) = existing_payouts
                    .iter()
                    .find(|(paid_name, _)| paid_name.eq_ignore_ascii_case(&name))
                {
                    transaction
                        .execute(
                            "INSERT INTO completed_split_payouts(
                                completed_split_item_id,member_name,paid_at
                             ) VALUES(?,?,?)",
                            params![id, name, paid_at],
                        )
                        .map_err(err)?;
                }
            }
        }
    }

    if disposition == "consumed" {
        transaction
            .execute(
                "DELETE FROM completed_split_payouts WHERE completed_split_item_id=?",
                [id],
            )
            .map_err(err)?;
        transaction
            .execute(
                "UPDATE completed_split_items
                 SET payout_status='completed',paid_at=COALESCE(paid_at,CURRENT_TIMESTAMP)
                 WHERE id=?",
                [id],
            )
            .map_err(err)?;
    } else {
        let unpaid: i64 = transaction
            .query_row(
                "SELECT COUNT(*) FROM completed_split_members m
                 LEFT JOIN completed_split_payouts p
                   ON p.completed_split_item_id=m.completed_split_item_id
                  AND p.member_name=m.member_name COLLATE NOCASE
                 WHERE m.completed_split_item_id=? AND p.member_name IS NULL",
                [id],
                |row| row.get(0),
            )
            .map_err(err)?;
        transaction
            .execute(
                "UPDATE completed_split_items
                 SET payout_status=CASE WHEN ?=0 THEN 'completed' ELSE 'pending' END,
                     paid_at=CASE WHEN ?=0 THEN COALESCE(paid_at,CURRENT_TIMESTAMP) ELSE NULL END
                 WHERE id=?",
                params![unpaid, unpaid, id],
            )
            .map_err(err)?;
    }
    transaction.commit().map_err(err)?;
    Ok(())
}

fn delete_split(connection: &rusqlite::Connection, key: String) -> Result<(), String> {
    if let Some(id) = key.strip_prefix("manual:") {
        connection
            .execute("DELETE FROM manual_split_list_items WHERE id=?", [id])
            .map_err(err)?;
    } else if let Some(id) = key.strip_prefix("loot:") {
        connection
            .execute("DELETE FROM split_loot_items WHERE loot_drop_id=?", [id])
            .map_err(err)?;
    }
    Ok(())
}

fn unsell_history(connection: &mut rusqlite::Connection, payload: &Value) -> Result<(), String> {
    let id = integer(payload, "id")?;
    let transaction = connection.transaction().map_err(err)?;
    let (item_name, mob_name, looter_name, value_pp, item_id, disposition) = transaction
        .query_row(
            "SELECT item_name,mob_name,looter_name,value_pp,item_id,disposition
             FROM completed_split_items WHERE id=?",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => "Sale record was not found".to_owned(),
            other => err(other),
        })?;
    if disposition != "sold" {
        return Err("Only sold split items can be returned to held loot".into());
    }
    let mob_id = if let Some(name) = mob_name.as_deref() {
        transaction
            .execute(
                "INSERT INTO mobs(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                [name],
            )
            .map_err(err)?;
        transaction
            .query_row(
                "SELECT id FROM mobs WHERE name=? COLLATE NOCASE",
                [name],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(err)?
    } else {
        None
    };
    transaction
        .execute(
            "INSERT INTO manual_split_list_items(item_name,mob_id,looter_name,payout_value_pp,item_id)
             VALUES(?,?,?,NULLIF(?,0),?)",
            params![item_name, mob_id, looter_name, value_pp, item_id],
        )
        .map_err(err)?;
    let restored_id = transaction.last_insert_rowid();
    transaction
        .execute(
            "INSERT INTO manual_split_list_members(split_list_item_id,member_name)
             SELECT ?,member_name FROM completed_split_members WHERE completed_split_item_id=?",
            params![restored_id, id],
        )
        .map_err(err)?;
    transaction
        .execute("DELETE FROM completed_split_items WHERE id=?", [id])
        .map_err(err)?;
    transaction.commit().map_err(err)?;
    Ok(())
}

fn set_split_member_payout(
    connection: &rusqlite::Connection,
    payload: &Value,
    paid: bool,
) -> Result<(), String> {
    let id = integer(payload, "id")?;
    let canonical = required(payload, "memberName")?;
    if paid {
        connection
            .execute(
                "INSERT OR REPLACE INTO completed_split_payouts(completed_split_item_id,member_name,paid_at)
                 SELECT m.completed_split_item_id,m.member_name,CURRENT_TIMESTAMP
                 FROM completed_split_members m
                 JOIN completed_split_items h ON h.id=m.completed_split_item_id
                 WHERE m.completed_split_item_id=? AND h.disposition='sold'
                   AND COALESCE((SELECT canonical_name FROM character_aliases a WHERE a.alias_name=m.member_name COLLATE NOCASE),m.member_name)=? COLLATE NOCASE",
                params![id, canonical],
            )
            .map_err(err)?;
    } else {
        connection
            .execute(
                "DELETE FROM completed_split_payouts
                 WHERE completed_split_item_id=? AND member_name IN (
                   SELECT m.member_name FROM completed_split_members m
                   WHERE m.completed_split_item_id=?
                     AND COALESCE((SELECT canonical_name FROM character_aliases a WHERE a.alias_name=m.member_name COLLATE NOCASE),m.member_name)=? COLLATE NOCASE
                 )",
                params![id, id, canonical],
            )
            .map_err(err)?;
    }
    let unpaid: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM completed_split_members m
             LEFT JOIN completed_split_payouts p ON p.completed_split_item_id=m.completed_split_item_id AND p.member_name=m.member_name COLLATE NOCASE
             WHERE m.completed_split_item_id=? AND p.member_name IS NULL",
            [id],
            |row| row.get(0),
        )
        .map_err(err)?;
    let all_paid = unpaid == 0;
    connection
        .execute(
            "UPDATE completed_split_items
             SET payout_status=CASE WHEN ? THEN 'completed' ELSE 'pending' END,
                 paid_at=CASE WHEN ? THEN COALESCE(paid_at,CURRENT_TIMESTAMP) ELSE NULL END
             WHERE id=? AND disposition='sold'",
            params![all_paid, all_paid, id],
        )
        .map_err(err)?;
    Ok(())
}

fn complete_split_payout_rows(
    connection: &mut rusqlite::Connection,
    payload: &Value,
) -> Result<(), String> {
    let ids = integers(payload, "ids");
    if ids.is_empty() || ids.len() > 2000 {
        return Err("Choose between 1 and 2000 pending payout rows".into());
    }
    let unique = ids.iter().copied().collect::<HashSet<_>>();
    if unique.len() != ids.len() {
        return Err("A payout row was selected more than once".into());
    }
    let transaction = connection.transaction().map_err(err)?;
    for id in ids {
        let updated = transaction
            .execute(
                "UPDATE completed_split_items
                 SET payout_status='completed',paid_at=CURRENT_TIMESTAMP
                 WHERE id=? AND disposition='sold' AND payout_status<>'completed'",
                [id],
            )
            .map_err(err)?;
        if updated == 0 {
            return Err(format!("Pending payout row {id} was not found"));
        }
        transaction
            .execute(
                "INSERT OR REPLACE INTO completed_split_payouts(
                    completed_split_item_id,member_name,paid_at
                 )
                 SELECT completed_split_item_id,member_name,CURRENT_TIMESTAMP
                 FROM completed_split_members WHERE completed_split_item_id=?",
                [id],
            )
            .map_err(err)?;
    }
    transaction.commit().map_err(err)?;
    Ok(())
}

pub(super) fn complete_split(
    connection: &rusqlite::Connection,
    payload: &Value,
) -> Result<(), String> {
    let key = required(payload, "key")?;
    let (table, id_col, members_table, fk, id) = if let Some(v) = key.strip_prefix("manual:") {
        (
            "manual_split_list_items",
            "id",
            "manual_split_list_members",
            "split_list_item_id",
            v,
        )
    } else {
        (
            "split_loot_items",
            "loot_drop_id",
            "split_loot_members",
            "split_loot_item_id",
            key.strip_prefix("loot:").ok_or("Invalid split key")?,
        )
    };
    let sql = format!(
        "SELECT item_name,looter_name,{} FROM {} WHERE {}=?",
        if table.starts_with("manual") {
            "(SELECT name FROM mobs WHERE id=mob_id)"
        } else {
            "mob_name"
        },
        table,
        id_col
    );
    let row: (String, Option<String>, Option<String>) = connection
        .query_row(&sql, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(err)?;
    connection.execute("INSERT INTO completed_split_items(item_name,mob_name,looter_name,value_pp,disposition,note,payout_status,paid_at) VALUES(?,?,?,?,?,?,CASE WHEN ?='consumed' THEN 'completed' ELSE 'pending' END,CASE WHEN ?='consumed' THEN CURRENT_TIMESTAMP ELSE NULL END)",params![row.0,row.2,row.1,integer(payload,"valuePp")?,required(payload,"disposition")?,payload.get("note").and_then(Value::as_str).unwrap_or(""),required(payload,"disposition")?,required(payload,"disposition")?]).map_err(err)?;
    let completed = connection.last_insert_rowid();
    let member_sql = if table.starts_with("manual") {
        format!("SELECT member_name FROM {members_table} WHERE {fk}=?")
    } else {
        "SELECT x.member_name FROM split_loot_members x JOIN split_loot_items s ON s.id=x.split_loot_item_id WHERE s.loot_drop_id=?".to_owned()
    };
    let member_names = {
        let mut st = connection.prepare(&member_sql).map_err(err)?;
        let values = st
            .query_map([id], |r| r.get::<_, String>(0))
            .map_err(err)?
            .filter_map(Result::ok)
            .collect::<Vec<_>>();
        values
    };
    for n in member_names {
        connection
            .execute(
                "INSERT INTO completed_split_members VALUES(?,?)",
                params![completed, n],
            )
            .map_err(err)?;
    }
    delete_split(connection, key)?;
    Ok(())
}

fn save_item(connection: &mut rusqlite::Connection, payload: &Value) -> Result<(), String> {
    let id = integer(payload, "id")?;
    let name = required(payload, "name")?;
    let now = Local::now().to_rfc3339();
    let original = payload.get("originalId").and_then(Value::as_i64);
    connection.execute("DELETE FROM master_items WHERE (item_id=? OR item_name=? COLLATE NOCASE) AND item_id<>?",params![id,name,id]).map_err(err)?;
    if let Some(old) = original {
        connection.execute("UPDATE master_items SET item_id=?,item_name=?,source='manual',updated_at=? WHERE item_id=?",params![id,name,now,old]).map_err(err)?;
    }
    connection.execute("INSERT INTO master_items(item_id,item_name,source,updated_at) VALUES(?,?,'manual',?) ON CONFLICT(item_id) DO UPDATE SET item_name=excluded.item_name,source='manual',updated_at=excluded.updated_at",params![id,name,now]).map_err(err)?;
    if let Some(old) = original {
        connection.execute("UPDATE item_market_values SET source_item_id=?,item_name=?,average_30d_pp=?,is_manual=1,fetched_at=? WHERE server='Green' AND transaction_type=0 AND source_item_id=?",params![id,name,integer(payload,"valuePp")?,now,old]).map_err(err)?;
    } else {
        connection.execute("INSERT INTO item_market_values(server,source_item_id,transaction_type,item_name,last_seen,average_30d_pp,fetched_at,is_manual) VALUES('Green',?,0,?,'Manual entry',?,?,1) ON CONFLICT(server,source_item_id,transaction_type) DO UPDATE SET item_name=excluded.item_name,average_30d_pp=excluded.average_30d_pp,fetched_at=excluded.fetched_at,is_manual=1",params![id,name,integer(payload,"valuePp")?,now]).map_err(err)?;
    }
    connection
        .execute(
            "UPDATE wts_group_items SET item_id=? WHERE item_name=? COLLATE NOCASE",
            params![id, name],
        )
        .map_err(err)?;
    Ok(())
}

fn save_aliases(connection: &mut rusqlite::Connection, payload: &Value) -> Result<(), String> {
    connection
        .execute("DELETE FROM character_aliases", [])
        .map_err(err)?;
    for group in payload
        .get("groups")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let canonical = required(&group, "canonical")?;
        for alias in strings(&group, "aliases") {
            connection.execute("INSERT OR REPLACE INTO character_aliases(alias_name,canonical_name) VALUES(?,?)",params![alias,canonical]).map_err(err)?;
        }
    }
    Ok(())
}

fn save_wts(connection: &mut rusqlite::Connection, payload: &Value) -> Result<(), String> {
    let character = required(payload, "character")?;
    let name = required(payload, "name")?;
    let now = Local::now().to_rfc3339();
    let id = payload.get("id").and_then(Value::as_i64);
    let group_id = if let Some(id) = id {
        connection
            .execute(
                "UPDATE wts_groups SET name=?,updated_at=? WHERE id=?",
                params![name, now, id],
            )
            .map_err(err)?;
        connection
            .execute("DELETE FROM wts_group_items WHERE wts_group_id=?", [id])
            .map_err(err)?;
        id
    } else {
        connection
            .execute(
                "INSERT INTO wts_groups(character_name,name,created_at,updated_at) VALUES(?,?,?,?)",
                params![character, name, now, now],
            )
            .map_err(err)?;
        connection.last_insert_rowid()
    };
    for (order, item) in strings(payload, "items").into_iter().enumerate() {
        let item_id = connection
            .query_row(
                "SELECT item_id FROM master_items WHERE item_name=? COLLATE NOCASE LIMIT 1",
                [&item],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map_err(err)?;
        connection.execute("INSERT INTO wts_group_items(wts_group_id,item_name,item_id,sort_order) VALUES(?,?,?,?)",params![group_id,item,item_id,order as i64]).map_err(err)?;
    }
    Ok(())
}

fn import_export(connection: &mut rusqlite::Connection, path: &Path) -> Result<(), String> {
    let filename = path
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or("Invalid export path")?;
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    import_export_text(connection, filename, &text, &path.display().to_string())
}

fn import_export_text(
    connection: &mut rusqlite::Connection,
    filename: &str,
    text: &str,
    source: &str,
) -> Result<(), String> {
    let character = filename.split('-').next().unwrap_or("").trim();
    if character.is_empty() {
        return Err("Export filename must begin with a character name".into());
    }
    let now = Local::now().to_rfc3339();
    let detail = if filename.to_ascii_lowercase().ends_with("-inventory.txt") {
        let items = parse_inventory(text);
        connection.execute("INSERT INTO inventory_characters(name,source_file,imported_at) VALUES(?,?,?) ON CONFLICT(name) DO UPDATE SET source_file=excluded.source_file,imported_at=excluded.imported_at",params![character,source,now]).map_err(err)?;
        let id: i64 = connection
            .query_row(
                "SELECT id FROM inventory_characters WHERE name=? COLLATE NOCASE",
                [character],
                |r| r.get(0),
            )
            .map_err(err)?;
        connection
            .execute("DELETE FROM inventory_items WHERE character_id=?", [id])
            .map_err(err)?;
        for (order, item) in items.iter().enumerate() {
            if let Some(item_id) = item.item_id.filter(|value| *value > 0) {
                upsert_inventory_master_item(connection, item_id, &item.item_name, &now)?;
            }
            connection.execute("INSERT INTO inventory_items(character_id,location,item_name,item_id,item_count,slots,sort_order) VALUES(?,?,?,?,?,?,?)",params![id,item.location,item.item_name,item.item_id,item.count,item.slots,order as i64]).map_err(err)?;
        }
        record_weapon_loadout(connection, character, source, &items)?;
        format!("Imported {} inventory rows for {character}", items.len())
    } else if filename.to_ascii_lowercase().ends_with("-spellbook.txt") {
        connection.execute("INSERT INTO spellbook_characters(name,source_file,imported_at) VALUES(?,?,?) ON CONFLICT(name) DO UPDATE SET source_file=excluded.source_file,imported_at=excluded.imported_at",params![character,source,now]).map_err(err)?;
        let id: i64 = connection
            .query_row(
                "SELECT id FROM spellbook_characters WHERE name=? COLLATE NOCASE",
                [character],
                |r| r.get(0),
            )
            .map_err(err)?;
        connection
            .execute("DELETE FROM spellbook_spells WHERE character_id=?", [id])
            .map_err(err)?;
        let mut count = 0;
        for (order, line) in text.lines().enumerate() {
            let mut cells = line.split('\t');
            let first = cells.next().unwrap_or("").trim();
            let second = cells.next().unwrap_or(first).trim();
            if second.is_empty() {
                continue;
            }
            connection.execute("INSERT INTO spellbook_spells(character_id,slot_number,spell_name,sort_order) VALUES(?,?,?,?)",params![id,first.parse::<i64>().ok(),second.trim_start_matches("Spell: "),order as i64]).map_err(err)?;
            count += 1;
        }
        format!("Imported {count} spellbook rows for {character}")
    } else {
        return Err("Choose an *-Inventory.txt or *-Spellbook.txt file".into());
    };
    let status = if source.starts_with("Dropped file:") {
        "manual import"
    } else {
        "auto import"
    };
    connection
        .execute(
            "INSERT INTO import_uploads(file_name,status,detail) VALUES(?,?,?)",
            params![filename, status, detail],
        )
        .map_err(err)?;
    Ok(())
}

fn record_weapon_loadout(
    connection: &rusqlite::Connection,
    character: &str,
    source: &str,
    items: &[crate::domain::inventory::InventoryItem],
) -> Result<(), String> {
    let equipped = |slot: &str| {
        items.iter().find(|item| {
            item.location.eq_ignore_ascii_case(slot) && !item.item_name.trim().is_empty()
        })
    };
    let primary = equipped("Primary");
    let secondary = equipped("Secondary");
    let captured_at = Local::now()
        .naive_local()
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    connection
        .execute(
            "INSERT INTO character_weapon_loadouts(
                character_name,captured_at,primary_weapon_name,primary_item_id,
                secondary_weapon_name,secondary_item_id,source_file
             ) VALUES(?,?,?,?,?,?,?)",
            params![
                character,
                captured_at,
                primary.map(|item| item.item_name.trim()),
                primary.and_then(|item| item.item_id),
                secondary.map(|item| item.item_name.trim()),
                secondary.and_then(|item| item.item_id),
                source
            ],
        )
        .map_err(err)?;
    Ok(())
}

fn upsert_inventory_master_item(
    connection: &rusqlite::Connection,
    item_id: i64,
    item_name: &str,
    now: &str,
) -> Result<(), String> {
    if item_name.trim().is_empty() {
        return Ok(());
    }
    connection.execute("DELETE FROM master_items WHERE (item_id=? OR item_name=? COLLATE NOCASE) AND NOT (item_id=? AND item_name=? COLLATE NOCASE)",params![item_id,item_name,item_id,item_name]).map_err(err)?;
    connection.execute("INSERT INTO master_items(item_id,item_name,source,updated_at) VALUES(?,?,'inventory',?) ON CONFLICT(item_id) DO UPDATE SET item_name=excluded.item_name,source='inventory',updated_at=excluded.updated_at",params![item_id,item_name,now]).map_err(err)?;
    connection
        .execute(
            "UPDATE wts_group_items SET item_id=? WHERE item_name=? COLLATE NOCASE",
            params![item_id, item_name],
        )
        .map_err(err)?;
    connection
        .execute(
            "UPDATE recipe_components SET item_id=? WHERE item_name=? COLLATE NOCASE",
            params![item_id, item_name],
        )
        .map_err(err)?;
    connection
        .execute(
            "UPDATE recipe_templates SET output_item_id=? WHERE name=? COLLATE NOCASE",
            params![item_id, item_name],
        )
        .map_err(err)?;
    Ok(())
}

fn remember(connection: &rusqlite::Connection, name: &str) -> Result<(), String> {
    connection
        .execute(
            "INSERT INTO known_members(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
            [name],
        )
        .map_err(err)?;
    Ok(())
}
fn required(value: &Value, key: &str) -> Result<String, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("{key} is required"))
}
fn optional(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}
fn integer(value: &Value, key: &str) -> Result<i64, String> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("{key} is required"))
}
fn strings(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}

fn integers(value: &Value, key: &str) -> Vec<i64> {
    value
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect()
}
fn err(error: rusqlite::Error) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        activity_history_snapshot, compact_combat_projection, damage_encounter_details,
        global_combat_snapshot, global_combat_snapshot_mode, mutate, normalize_compound,
        page_fields, page_snapshot, snapshot,
    };
    use crate::infrastructure::database::Database;
    use rusqlite::params;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn compounds_page_loads_every_dataset_used_by_its_workflows() {
        let fields = page_fields("compounds");
        for required in [
            "compound",
            "items",
            "inventory",
            "members",
            "splits",
            "aliases",
            "wts",
        ] {
            assert!(
                fields.contains(&required),
                "missing compounds page field: {required}"
            );
        }
    }

    #[test]
    fn wardrobe_page_loads_shared_master_values_without_roster_payloads() {
        assert_eq!(page_fields("wardrobe"), &["items"]);
    }

    #[test]
    fn dps_calculator_loads_only_equipment_and_character_profiles() {
        assert_eq!(
            page_fields("dps-calculator"),
            &["inventory", "characterProfiles"]
        );
    }

    #[test]
    fn spell_research_loads_only_inventory_and_its_catalog() {
        assert_eq!(
            page_fields("spell-research"),
            &["inventory", "researchCatalog"]
        );
    }

    #[test]
    fn normalizes_v2_compound_components_without_losing_metadata() {
        let value = normalize_compound(json!({
            "projects":[{"id":"p1","name":"Cloak of Confusion","itemId":21597,"components":[{
                "name":"A Blue Throne","itemId":18359,"required":1,"received":0,
                "value":22915,"owners":["Youngman"]
            }]}],
            "templates":[{"id":"t1","name":"Saved cloak","components":[{
                "name":"A Blue Throne","itemId":18359,"required":2,"value":22915
            }]}],"activeId":"p1"
        }));
        let component = &value["projects"][0]["components"][0];
        assert_eq!(component["itemName"], "A Blue Throne");
        assert_eq!(component["contributors"], json!(["Youngman"]));
        assert_eq!(component["itemId"], 18359);
        assert_eq!(component["value"], 22915);
        assert_eq!(value["activeId"], "p1");
        let template_component = &value["templates"][0]["components"][0];
        assert_eq!(template_component["itemName"], "A Blue Throne");
        assert_eq!(template_component["itemId"], 18359);
        assert_eq!(template_component["required"], 2);
        assert_eq!(template_component["valuePp"], 22915);
    }

    #[test]
    fn damage_snapshot_and_detail_share_the_same_persisted_encounter() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute(
            "INSERT INTO damage_encounters(
                character_name,mob_name,started_at,last_damage_at,total_damage,melee_damage,
                spell_damage,hit_count,max_hit,outcome,source_file,first_source_offset,last_source_offset
             ) VALUES('Youngman','a frost giant','2026-09-05 10:00:00','2026-09-05 10:00:02',
                      350,100,250,2,250,'slain','eqlog_Youngman_P1999Green.txt',1,2)",
            [],
        ).unwrap();
        let encounter_id = connection.last_insert_rowid();
        connection.execute(
            "INSERT INTO damage_events(
                encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,source_offset,attacker_name
             ) VALUES(?,'2026-09-05 10:00:00','melee','slash',100,'raw one',
                      'eqlog_Youngman_P1999Green.txt',1,'Youngman'),
                     (?,'2026-09-05 10:00:02','spell','non-melee',250,'raw two',
                      'eqlog_Youngman_P1999Green.txt',2,'Legiteral')",
            [encounter_id, encounter_id],
        ).unwrap();
        connection
            .execute(
                "INSERT INTO damage_received_events(
                encounter_id,happened_at,attacker_name,target_name,attack_kind,damage,
                raw_line,source_file,source_offset
             ) VALUES(?,'2026-09-05 10:00:01','a frost giant','Youngman','hit',90,
                      'incoming one','eqlog_Youngman_P1999Green.txt',3),
                     (?,'2026-09-05 10:00:02','a frost giant','Legiteral','bash',60,
                      'incoming two','eqlog_Youngman_P1999Green.txt',4)",
                [encounter_id, encounter_id],
            )
            .unwrap();
        drop(connection);

        let overview = snapshot(&database).unwrap();
        assert_eq!(overview["damageEncounterCount"], 1);
        assert_eq!(overview["damageDistinctMobCount"], 1);
        assert_eq!(overview["damageEncounters"][0]["totalDamage"], 350);
        assert_eq!(
            overview["damageEncounters"][0]["players"][0]["name"],
            "Legiteral"
        );
        assert_eq!(
            overview["damageEncounters"][0]["players"][0]["totalDamage"],
            250
        );
        assert_eq!(
            overview["damageEncounters"][0]["players"][1]["name"],
            "Youngman"
        );
        assert_eq!(overview["damageEncounters"][0]["incomingDamage"], 150);
        assert_eq!(
            overview["damageEncounters"][0]["damageTargets"][0]["name"],
            "Youngman"
        );
        assert_eq!(
            overview["damageEncounters"][0]["damageTargets"][1]["name"],
            "Legiteral"
        );
        let detail = damage_encounter_details(&database, encounter_id).unwrap();
        assert_eq!(detail["mobName"], "a frost giant");
        assert_eq!(detail["events"].as_array().unwrap().len(), 2);
        assert_eq!(detail["events"][1]["damage"], 250);
        assert_eq!(detail["events"][1]["attacker"], "Legiteral");
        assert_eq!(detail["incomingDamage"], 150);
        assert_eq!(detail["incomingEvents"].as_array().unwrap().len(), 2);
        assert_eq!(detail["incomingEvents"][0]["target"], "Youngman");
    }

    #[test]
    fn damage_snapshot_exposes_the_active_characters_latest_weapon_loadout() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('active_character','Youngman')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO character_weapon_loadouts(
                    character_name,captured_at,primary_weapon_name,primary_item_id,
                    secondary_weapon_name,secondary_item_id,source_file
                 ) VALUES
                    ('Youngman','2026-09-05 09:00:00','Old Sword',1,NULL,NULL,'old.txt'),
                    ('Youngman','2026-09-05 10:00:00','New Sword',2,'New Dagger',3,'new.txt'),
                    ('SomeoneElse','2026-09-05 11:00:00','Wrong Sword',4,NULL,NULL,'wrong.txt')",
                [],
            )
            .unwrap();
        drop(connection);

        let overview = snapshot(&database).unwrap();
        assert_eq!(overview["currentWeaponLoadout"]["character"], "Youngman");
        assert_eq!(overview["currentWeaponLoadout"]["primary"], "New Sword");
        assert_eq!(overview["currentWeaponLoadout"]["primaryItemId"], 2);
        assert_eq!(overview["currentWeaponLoadout"]["secondary"], "New Dagger");
        assert_eq!(overview["currentWeaponLoadout"]["secondaryItemId"], 3);
    }

    #[test]
    fn inventory_ids_become_authoritative_for_master_items_and_wts() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute("INSERT INTO wts_groups(character_name,name,created_at,updated_at) VALUES('Khards','Tunnel',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)",[]).unwrap();
        let group_id = connection.last_insert_rowid();
        connection.execute("INSERT INTO wts_group_items(wts_group_id,item_name,item_id,sort_order) VALUES(?,?,999,0)",params![group_id,"A Blue Crown"]).unwrap();
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        mutate(&database,"inventory.importFiles",&json!({"files":[{"name":"Khards-Inventory.txt","text":"Primary\tA Blue Crown\t12345\t1\nSecondary\tOffhand Test\t54321\t1\n"}]})).unwrap();

        let connection = database.connect().unwrap();
        let master_id: i64 = connection
            .query_row(
                "SELECT item_id FROM master_items WHERE item_name='A Blue Crown' COLLATE NOCASE",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let wts_id: i64 = connection
            .query_row(
                "SELECT item_id FROM wts_group_items WHERE wts_group_id=?",
                [group_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((master_id, wts_id), (12345, 12345));
        let loadout: (Option<String>, Option<String>) = connection
            .query_row(
                "SELECT primary_weapon_name,secondary_weapon_name
                 FROM character_weapon_loadouts WHERE character_name='Khards'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            loadout,
            (Some("A Blue Crown".into()), Some("Offhand Test".into()))
        );
        drop(connection);
        let value = snapshot(&database).unwrap();
        let crown = value["inventory"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["itemName"] == "A Blue Crown")
            .unwrap();
        assert_eq!(crown["iconId"], 653);
    }

    #[test]
    fn inventory_snapshot_rejects_foreign_catalog_id_collisions() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();

        mutate(
            &database,
            "inventory.importFiles",
            &json!({"files":[{"name":"Daydrinker-Inventory.txt","text":"Primary\tStaff of the Serpent\t2656\t1\n"}]}),
        )
        .unwrap();

        let value = snapshot(&database).unwrap();
        let staff = &value["inventory"][0];
        assert_eq!(staff["itemName"], "Staff of the Serpent");
        assert_eq!(staff["itemId"], 2656);
        assert_eq!(staff["iconId"], 2865);
        assert_eq!(staff["idFile"], "IT157");
        assert_eq!(staff["itemType"], 3);
        assert_eq!(staff["material"], 0);
    }
    #[test]
    fn merchant_snapshot_compares_asking_and_pigparse_prices() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute("INSERT INTO master_items(item_id,item_name,source) VALUES(42,'This Item','market')",[]).unwrap();
        connection.execute("INSERT INTO item_market_values(server,source_item_id,transaction_type,item_name,last_seen,average_30d_pp,fetched_at) VALUES('Green',42,0,'This Item','Today',1750,CURRENT_TIMESTAMP)",[]).unwrap();
        connection.execute("INSERT INTO merchant_messages(happened_at,kind,speaker_name,message,raw_line,source_file,source_offset) VALUES(CURRENT_TIMESTAMP,'wts','Trader','WTS This Item 1300','raw','eqlog_Test_P1999Green.txt',1)",[]).unwrap();
        let message_id = connection.last_insert_rowid();
        connection.execute("INSERT INTO merchant_message_items(merchant_message_id,item_name,item_id,asking_price_pp,sort_order) VALUES(?,'This Item',42,1300,0)",[message_id]).unwrap();
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        let value = snapshot(&database).unwrap();
        assert_eq!(value["merchant"][0]["items"][0]["askingPricePp"], 1300);
        assert_eq!(value["merchant"][0]["items"][0]["marketValuePp"], 1750);
        assert_eq!(value["merchant"][0]["items"][0]["marketCount30d"], 0);
    }

    #[test]
    fn merchant_deletes_can_be_scoped_by_panel_and_person() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        for (offset, kind, speaker) in [
            (1, "wts", "Trader"),
            (2, "wts", "Other"),
            (3, "wtb", "Trader"),
            (4, "tell", "Trader"),
        ] {
            connection.execute("INSERT INTO merchant_messages(happened_at,kind,speaker_name,message,raw_line,source_file,source_offset) VALUES(CURRENT_TIMESTAMP,?,?,?,?,'eqlog_Test_P1999Green.txt',?)",params![kind,speaker,format!("{kind} message"),format!("raw {offset}"),offset]).unwrap();
        }
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        mutate(
            &database,
            "merchant.delete",
            &json!({"kind":"wts","speakerName":"Trader"}),
        )
        .unwrap();
        let connection = database.connect().unwrap();
        let remaining_wts: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM merchant_messages WHERE kind='wts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let trader_other_panels: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM merchant_messages WHERE speaker_name='Trader'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((remaining_wts, trader_other_panels), (1, 2));
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        mutate(&database, "merchant.delete", &json!({"kind":"wts"})).unwrap();
        let connection = database.connect().unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT COUNT(*) FROM merchant_messages WHERE kind='wts'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn linked_loot_snapshot_associates_primary_value_by_item_name() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute(
            "INSERT INTO master_items(item_id,item_name,source) VALUES(42,'A Blue Crown','market')",
            [],
        ).unwrap();
        connection.execute(
            "INSERT INTO item_market_values(server,source_item_id,transaction_type,item_name,last_seen,average_30d_pp,count_30d,fetched_at)
             VALUES('Green',42,0,'A Blue Crown','Today',1750,9,CURRENT_TIMESTAMP)",
            [],
        ).unwrap();
        connection.execute(
            "INSERT INTO linked_loot_items(happened_at,channel,speaker_name,item_name,raw_line,source_file,source_offset,link_index)
             VALUES('2026-08-19 12:00:00','guild','Posed','a blue crown','raw','eqlog_Youngman_P1999Green.txt',42,0)",
            [],
        ).unwrap();
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        let value = snapshot(&database).unwrap();
        let linked = &value["linkedLoot"][0];
        assert_eq!(linked["speakerName"], "Posed");
        assert_eq!(linked["channel"], "guild");
        assert_eq!(linked["itemId"], 42);
        assert_eq!(linked["valuePp"], 1750);
        assert_eq!(linked["count30d"], 9);
    }

    #[test]
    fn linked_loot_snapshot_prefers_exact_name_when_inventory_and_market_ids_differ() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO master_items(item_id,item_name,source) VALUES(10383,'Rod of Oblations','inventory')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO item_market_values(server,source_item_id,transaction_type,item_name,last_seen,average_30d_pp,count_30d,fetched_at)
                 VALUES('Green',15549,0,'Rod of Oblations','Today',135,40,CURRENT_TIMESTAMP)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO linked_loot_items(happened_at,channel,speaker_name,item_name,raw_line,source_file,source_offset,link_index)
                 VALUES('2026-08-29 13:21:50','group','Youngman','Rod of Oblations','raw','eqlog_Youngman_P1999Green.txt',4000,0)",
                [],
            )
            .unwrap();
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        let value = snapshot(&database).unwrap();
        let linked = &value["linkedLoot"][0];
        assert_eq!(linked["itemId"], 10383);
        assert_eq!(linked["valuePp"], 135);
        assert_eq!(linked["count30d"], 40);
        assert_eq!(linked["valueBasis"], "30-day WTS");
    }

    #[test]
    fn linked_loot_snapshot_associates_price_by_master_id_across_name_variants() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO master_items(item_id,item_name,source) VALUES(20819,'Elders Earring','inventory')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO item_market_values(server,source_item_id,transaction_type,item_name,last_seen,average_30d_pp,count_30d,average_60d_pp,count_60d,fetched_at)
                 VALUES('Green',20819,1,'Elder''s Earring','Today',0,0,7400,11,CURRENT_TIMESTAMP)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO linked_loot_items(happened_at,channel,speaker_name,item_name,raw_line,source_file,source_offset,link_index)
                 VALUES('2026-08-28 23:33:12','group','Lith','Elders Earring','raw','eqlog_Gnorby_P1999Green.txt',3571,0)",
                [],
            )
            .unwrap();
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        let stored_item_id: i64 = database
            .connect()
            .unwrap()
            .query_row("SELECT item_id FROM linked_loot_items LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(stored_item_id, 20819);
        let value = snapshot(&database).unwrap();
        let linked = &value["linkedLoot"][0];
        assert_eq!(linked["itemId"], 20819);
        assert_eq!(linked["valuePp"], 7400);
        assert_eq!(linked["count30d"], 11);
        assert_eq!(linked["valueBasis"], "60-day WTB");
    }

    #[test]
    fn linked_loot_rescan_recovers_real_clickable_links_without_replaying_group_state() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        let first = format!("\u{12}{}A Blue Crown\u{12}", "0".repeat(45));
        let second = format!("\u{12}{}White Dragon Scale\u{12}", "F".repeat(45));
        std::fs::write(
            &log,
            format!(
                "[Thu Aug 27 12:41:43 2026] Dubbyl tells the group, 'Look: {first} / {second}'\r\n"
            ),
        )
        .unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO master_items(item_id,item_name,source) VALUES
                 (1,'A Blue Crown','test'),
                 (2,'White Dragon Scale','test'),
                 (3,'Crown','test'),
                 (4,'Dark Ember','test'),
                 (5,'Gauntlets of the Black','test')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('active_log_path',?),('active_character','Youngman')",
                [log.display().to_string()],
            )
            .unwrap();
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(
                b"[Thu Aug 27 12:41:44 2026] Dubbyl tells the guild, 'Anyone need A Blue Crown or White Dragon Scale tonight?'\r\n",
            )
            .unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(
                b"[Thu Aug 27 12:41:45 2026] You tell your party, 'Dark Ember, Gauntlets of the BlackDark Ember'\r\n",
            )
            .unwrap();

        let first_result = mutate(&database, "linked.rescan", &json!({})).unwrap();
        let second_result = mutate(&database, "linked.rescan", &json!({})).unwrap();
        assert_eq!(first_result["found"], 7);
        assert_eq!(first_result["inserted"], 7);
        assert_eq!(second_result["inserted"], 0);

        let connection = database.connect().unwrap();
        let linked = connection
            .query_row("SELECT COUNT(*) FROM linked_loot_items", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        let group = connection
            .query_row("SELECT COUNT(*) FROM current_group", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!((linked, group), (7, 0));
    }

    #[test]
    fn linked_loot_rescan_recovers_a_partial_guild_roll_list_without_duplicates() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Valryte_P1999Green.txt");
        let raw = "[Mon Dec 07 18:25:16 2026] Logan tells the guild, 'Bracelet of Exertion, Honeyed Nectar 333, Virulent Poison 222'";
        std::fs::write(&log, format!("{raw}\r\n")).unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('active_log_path',?),('active_character','Valryte')",
                [log.display().to_string()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO linked_loot_items(happened_at,channel,speaker_name,item_name,raw_line,source_file,source_offset,link_index)
                 VALUES('2026-12-07 18:25:16','guild','Logan','Virulent Poison',?,?,0,0)",
                params![raw, log.display().to_string()],
            )
            .unwrap();
        drop(connection);

        let first = mutate(&database, "linked.rescan", &json!({})).unwrap();
        let second = mutate(&database, "linked.rescan", &json!({})).unwrap();
        assert_eq!(first["found"], 3);
        assert_eq!(second["inserted"], 0);
        let connection = database.connect().unwrap();
        let mut query = connection
            .prepare("SELECT item_name FROM linked_loot_items ORDER BY link_index")
            .unwrap();
        let names = query
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            names,
            ["Bracelet of Exertion", "Honeyed Nectar", "Virulent Poison"]
        );
    }

    #[test]
    fn linked_loot_rescan_corrects_a_previous_short_suffix_match() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        let raw = "[Fri Aug 28 12:47:23 2026] Balbazak tells the group, 'Dusty Rusted Shackles where did that other lizard go'";
        std::fs::write(&log, format!("{raw}\r\n")).unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('active_log_path',?),('active_character','Youngman')",
                [log.display().to_string()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO linked_loot_items(happened_at,channel,speaker_name,item_name,raw_line,source_file,source_offset,link_index)
                 VALUES('2026-08-28 12:47:23','group','Balbazak','Shackles',?,?,0,0)",
                params![raw, log.display().to_string()],
            )
            .unwrap();
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        let result = mutate(&database, "linked.rescan", &json!({})).unwrap();
        assert_eq!(result["inserted"], 1);
        let connection = database.connect().unwrap();
        let corrected = connection
            .query_row("SELECT item_name FROM linked_loot_items", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap();
        assert_eq!(corrected, "Dusty Rusted Shackles");
    }

    #[test]
    fn tracked_loot_survives_deleting_the_source_loot() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute(
            "INSERT INTO loot_drops(happened_at,item_name,mob_name,looter_name,raw_line,source_file,source_offset)
             VALUES('2026-08-19 12:00:00','A Blue Crown','a mortiferous golem','Youngman','raw','eqlog_Youngman_P1999Green.txt',42)",
            [],
        ).unwrap();
        let loot_id = connection.last_insert_rowid();
        connection.execute(
            "INSERT INTO loot_drop_members(loot_drop_id,member_name) VALUES(?,'Youngman'),(?,'Posed')",
            params![loot_id, loot_id],
        ).unwrap();
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        mutate(&database, "loot.track", &json!({"id":loot_id})).unwrap();
        mutate(&database, "loot.track", &json!({"id":loot_id})).unwrap();

        let live = page_snapshot(&database, "live").unwrap();
        assert_eq!(live["tracked"].as_array().unwrap().len(), 1);
        assert_eq!(live["tracked"][0]["sourceLootId"], loot_id);

        mutate(&database, "loot.delete", &json!({"ids":[loot_id]})).unwrap();

        let value = snapshot(&database).unwrap();
        assert_eq!(value["loot"].as_array().unwrap().len(), 0);
        assert_eq!(value["tracked"].as_array().unwrap().len(), 1);
        let tracked = &value["tracked"][0];
        assert_eq!(tracked["itemName"], "A Blue Crown");
        assert_eq!(tracked["mobName"], "a mortiferous golem");
        assert_eq!(tracked["looterName"], "Youngman");
        assert_eq!(tracked["attendees"], json!(["Posed", "Youngman"]));
    }

    #[test]
    fn split_payouts_complete_independently_and_respect_aliases() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute(
            "INSERT INTO completed_split_items(item_name,value_pp,disposition,note,payout_status) VALUES('Shared Item',300,'sold','','pending')",
            [],
        ).unwrap();
        let item_id = connection.last_insert_rowid();
        connection.execute(
            "INSERT INTO completed_split_members(completed_split_item_id,member_name) VALUES(?,'Main'),(?,'Alt'),(?,'Friend')",
            params![item_id,item_id,item_id],
        ).unwrap();
        connection
            .execute(
                "INSERT INTO character_aliases(alias_name,canonical_name) VALUES('Alt','Main')",
                [],
            )
            .unwrap();
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        mutate(
            &database,
            "history.payout.member.complete",
            &json!({"id":item_id,"memberName":"Main"}),
        )
        .unwrap();
        let connection = database.connect().unwrap();
        let paid_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM completed_split_payouts WHERE completed_split_item_id=?",
                [item_id],
                |row| row.get(0),
            )
            .unwrap();
        let status: String = connection
            .query_row(
                "SELECT payout_status FROM completed_split_items WHERE id=?",
                [item_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((paid_count, status), (2, "pending".to_owned()));
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        mutate(
            &database,
            "history.payout.member.complete",
            &json!({"id":item_id,"memberName":"Friend"}),
        )
        .unwrap();
        let value = snapshot(&database).unwrap();
        assert_eq!(value["history"][0]["payoutStatus"], "completed");
        assert_eq!(value["history"][0]["payouts"].as_array().unwrap().len(), 3);

        mutate(
            &database,
            "history.payout.member.reopen",
            &json!({"id":item_id,"memberName":"Main"}),
        )
        .unwrap();
        let value = snapshot(&database).unwrap();
        assert_eq!(value["history"][0]["payoutStatus"], "pending");
        assert_eq!(value["history"][0]["payouts"].as_array().unwrap().len(), 1);
        assert_eq!(value["history"][0]["payouts"][0]["name"], "Friend");
    }
    #[test]
    fn editing_a_sale_can_add_a_pending_participant_without_losing_paid_players() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO completed_split_items(
                item_name,value_pp,disposition,note,payout_status,paid_at
             ) VALUES('Shared Item',300,'sold','original','completed','2026-09-01')",
                [],
            )
            .unwrap();
        let item_id = connection.last_insert_rowid();
        connection
            .execute(
                "INSERT INTO completed_split_members(completed_split_item_id,member_name)
             VALUES(?,'Main'),(?,'Friend')",
                params![item_id, item_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO completed_split_payouts(completed_split_item_id,member_name,paid_at)
             VALUES(?,'Main','2026-09-02'),(?,'Friend','2026-09-03')",
                params![item_id, item_id],
            )
            .unwrap();
        drop(connection);

        mutate(
            &database,
            "history.save",
            &json!({
                "id":item_id,
                "disposition":"sold",
                "valuePp":300,
                "note":"added late participant",
                "attendees":["Main","Friend","Newperson"]
            }),
        )
        .unwrap();

        let value = snapshot(&database).unwrap();
        let history = &value["history"][0];
        assert_eq!(history["attendees"], json!(["Friend", "Main", "Newperson"]));
        assert_eq!(history["payoutStatus"], "pending");
        assert_eq!(history["paidAt"], json!(null));
        assert_eq!(history["payouts"].as_array().unwrap().len(), 2);
        assert!(history["payouts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|payout| payout["name"] != "Newperson"));
    }

    #[test]
    fn unselling_restores_one_sale_to_held_with_identity_and_participants() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute("INSERT INTO master_items(item_id,item_name,source) VALUES(77,'Peacebringer','test')",[]).unwrap();
        connection.execute("INSERT INTO completed_split_items(item_name,mob_name,looter_name,value_pp,disposition,note,payout_status,item_id) VALUES('Peacebringer','Grenn','Seller',900,'sold','mistake','completed',77)",[]).unwrap();
        let history_id = connection.last_insert_rowid();
        connection.execute("INSERT INTO completed_split_members(completed_split_item_id,member_name) VALUES(?,'Seller'),(?,'Friend')",params![history_id,history_id]).unwrap();
        connection.execute("INSERT INTO completed_split_payouts(completed_split_item_id,member_name,paid_at) VALUES(?,'Seller','2026-09-09')",[history_id]).unwrap();
        drop(connection);

        mutate(&database, "history.unsell", &json!({"id":history_id})).unwrap();
        let value = snapshot(&database).unwrap();
        assert!(value["history"].as_array().unwrap().is_empty());
        assert_eq!(value["splits"].as_array().unwrap().len(), 1);
        let restored = &value["splits"][0];
        assert_eq!(restored["itemName"], "Peacebringer");
        assert_eq!(restored["mobName"], "Grenn");
        assert_eq!(restored["looterName"], "Seller");
        assert_eq!(restored["payoutValuePp"], 900);
        assert_eq!(restored["attendees"], json!(["Friend", "Seller"]));
        let connection = database.connect().unwrap();
        let item_id: Option<i64> = connection
            .query_row("SELECT item_id FROM manual_split_list_items", [], |row| {
                row.get(0)
            })
            .unwrap();
        let payout_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM completed_split_payouts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!((item_id, payout_count), (Some(77), 0));
    }

    #[test]
    fn completing_payout_rows_marks_every_member_and_rolls_back_invalid_batches() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute("INSERT INTO completed_split_items(id,item_name,value_pp,disposition,payout_status) VALUES(1,'First',100,'sold','pending'),(2,'Second',200,'sold','pending'),(3,'Third',300,'sold','pending')",[]).unwrap();
        connection.execute("INSERT INTO completed_split_members(completed_split_item_id,member_name) VALUES(1,'Main'),(1,'Friend'),(2,'Main'),(3,'Main')",[]).unwrap();
        drop(connection);

        mutate(
            &database,
            "history.payout.rows.complete",
            &json!({"ids":[1,2]}),
        )
        .unwrap();
        let connection = database.connect().unwrap();
        let completed:i64=connection.query_row("SELECT COUNT(*) FROM completed_split_items WHERE id IN (1,2) AND payout_status='completed' AND paid_at IS NOT NULL",[],|row|row.get(0)).unwrap();
        let payouts:i64=connection.query_row("SELECT COUNT(*) FROM completed_split_payouts WHERE completed_split_item_id IN (1,2)",[],|row|row.get(0)).unwrap();
        assert_eq!((completed, payouts), (2, 3));
        drop(connection);

        assert!(mutate(
            &database,
            "history.payout.rows.complete",
            &json!({"ids":[3,999]})
        )
        .is_err());
        let connection = database.connect().unwrap();
        let third:(String,i64)=connection.query_row("SELECT payout_status,(SELECT COUNT(*) FROM completed_split_payouts WHERE completed_split_item_id=3) FROM completed_split_items WHERE id=3",[],|row|Ok((row.get(0)?,row.get(1)?))).unwrap();
        assert_eq!(third, ("pending".to_owned(), 0));
    }

    #[test]
    fn activity_history_snapshot_resolves_shared_item_values() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute(
            "INSERT INTO master_items(item_id,item_name,source) VALUES(77,'Blue Diamond','test')",
            [],
        ).unwrap();
        connection.execute(
            "INSERT INTO item_market_values(server,source_item_id,transaction_type,item_name,last_seen,count_30d,average_30d_pp,fetched_at)
             VALUES('Green',77,0,'Blue Diamond','2026-09-04',4,250,'2026-09-04')",
            [],
        ).unwrap();
        Database::refresh_item_values(&connection).unwrap();
        connection.execute(
            "INSERT INTO activity_loot_history(happened_at,character_name,item_name,looter_name,raw_line,source_file,source_offset)
             VALUES('2026-09-04 12:00:00','Youngman','Blue Diamond','Youngman','loot raw','eqlog_Youngman_P1999Green.txt',1)",
            [],
        ).unwrap();
        connection.execute(
            "INSERT INTO activity_offer_history(happened_at,character_name,offerer_name,item_name,item_index,raw_line,source_file,source_offset)
             VALUES('2026-09-04 12:01:00','Posed','Youngman','Blue Diamond',0,'offer raw','eqlog_Posed_P1999Green.txt',1)",
            [],
        ).unwrap();
        connection.execute(
            "INSERT INTO activity_level_history(happened_at,character_name,level,direction,raw_line,source_file,source_offset)
             VALUES('2026-09-04 12:02:00','Posed',54,'gained','level raw','eqlog_Posed_P1999Green.txt',2)",
            [],
        ).unwrap();
        drop(connection);

        let value = activity_history_snapshot(&database).unwrap();
        assert_eq!(value["loot"][0]["valuePp"], 250);
        assert_eq!(value["loot"][0]["valueBasis"], "30-day WTS");
        assert_eq!(value["offers"][0]["itemId"], 77);
        assert_eq!(value["offers"][0]["valueSamples"], 4);
        assert_eq!(value["levels"][0]["character"], "Posed");
        assert_eq!(value["levels"][0]["level"], 54);
        assert_eq!(value["levels"][0]["direction"], "gained");
    }

    #[test]
    fn snapshot_uses_zero_samples_for_items_without_a_catalog_match() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();

        connection.execute(
            "INSERT INTO loot_drops(happened_at,item_name,raw_line,source_file,source_offset) VALUES('2026-09-04 12:00:00','Unknown Loot','raw','eqlog_Test_P1999Green.txt',1)",
            [],
        ).unwrap();
        connection
            .execute(
                "INSERT INTO manual_split_list_items(item_name) VALUES('Unknown Split')",
                [],
            )
            .unwrap();
        connection.execute(
            "INSERT INTO inventory_characters(name,source_file,imported_at) VALUES('Test','Test-Inventory.txt','2026-09-04 12:00:00')",
            [],
        ).unwrap();
        let character_id = connection.last_insert_rowid();
        connection.execute(
            "INSERT INTO inventory_items(character_id,location,item_name,item_count,sort_order) VALUES(?1,'Carried','Unknown Inventory',1,1)",
            [character_id],
        ).unwrap();
        drop(connection);

        let value = snapshot(&database).unwrap();
        assert_eq!(value["loot"][0]["valueSamples"], 0);
        assert_eq!(value["splits"][0]["marketValueSamples"], 0);
        assert_eq!(value["inventory"][0]["valueSamples"], 0);
    }
    #[test]
    fn page_snapshot_only_queries_the_requested_feature_data() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO loot_drops(happened_at,item_name,raw_line,source_file,source_offset)
             VALUES('2026-09-06 12:00:00','A White Throne','loot','eqlog_Test_P1999Green.txt',1)",
                [],
            )
            .unwrap();
        connection.execute(
            "INSERT INTO damage_encounters(character_name,mob_name,started_at,last_damage_at,total_damage,melee_damage,spell_damage,hit_count,max_hit,outcome,source_file,first_source_offset,last_source_offset)
             VALUES('Test','a test mob','2026-09-06 12:00:00','2026-09-06 12:00:01',10,10,0,1,10,'slain','eqlog_Test_P1999Green.txt',2,2)",
            [],
        ).unwrap();
        connection.execute(
            "INSERT INTO guild_slow_calls(happened_at,character_name,speaker_name,mob_name,message,raw_line,source_file,source_offset)
             VALUES('2026-09-06 12:00:00','Test','Shaman','a test mob','slow a test mob','slow a test mob','eqlog_Test_P1999Green.txt',3)",
            [],
        ).unwrap();
        drop(connection);

        let live = page_snapshot(&database, "live").unwrap();
        assert_eq!(live["loot"].as_array().unwrap().len(), 1);
        assert!(live["damageEncounters"].as_array().unwrap().is_empty());
        assert!(live["questCatalog"].as_array().unwrap().is_empty());
        assert_eq!(live["damageEncounterCount"], 0);

        let damage = page_snapshot(&database, "damage").unwrap();
        assert!(damage["loot"].as_array().unwrap().is_empty());
        assert_eq!(damage["damageEncounters"].as_array().unwrap().len(), 1);
        assert_eq!(damage["guildSlowCalls"][0]["mobName"], "a test mob");
        assert_eq!(damage["damageEncounterCount"], 1);

        let quests = page_snapshot(&database, "quest-items").unwrap();
        assert_eq!(quests["questCatalog"].as_array().unwrap().len(), 917);
        assert!(quests["loot"].as_array().unwrap().is_empty());
        assert!(quests["damageEncounters"].as_array().unwrap().is_empty());

        let complete = snapshot(&database).unwrap();
        assert_eq!(complete["loot"].as_array().unwrap().len(), 1);
        assert_eq!(complete["damageEncounters"].as_array().unwrap().len(), 1);
    }
    #[test]
    fn cached_global_recent_damage_matches_sql_and_uses_legacy_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute_batch("INSERT INTO damage_encounters(id,character_name,mob_name,started_at,last_damage_at,outcome,source_file,first_source_offset,last_source_offset)
            VALUES(1,'Test','Target',datetime('now','localtime','-120 seconds'),datetime('now','localtime'),'active','fixture',1,4);
            INSERT INTO damage_events(encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,source_offset,attacker_name) VALUES
            (1,datetime('now','localtime','-100 seconds'),'melee','hit',100,'fixture','fixture',1,'Test'),
            (1,datetime('now','localtime'),'melee','hit',20,'fixture','fixture',2,'Test'),
            (1,datetime('now','localtime'),'melee','hit',30,'fixture','fixture',3,'TEST'),
            (1,datetime('now','localtime'),'melee','hit',40,'fixture','fixture',4,'Friend');").unwrap();
        let model = super::LiveCombatModel::new(true);
        let compare = || {
            let uncached = global_combat_snapshot(&database).unwrap();
            let mut cached =
                super::global_combat_snapshot_with_model(&database, true, Some(&model)).unwrap();
            assert_eq!(cached["damageEncounters"][0]["liveChartCached"], true);
            cached["damageEncounters"][0]["liveChartCached"] = json!(false);
            assert_eq!(uncached["damageEncounters"], cached["damageEncounters"]);
            cached
        };
        let status = compare();
        let players = status["damageEncounters"][0]["players"].as_array().unwrap();
        assert_eq!(players[0]["recentDamage12"], 50);
        assert_eq!(players[1]["recentDamage12"], 40);
        assert_eq!(model.stats().served, 1);
        connection
            .execute(
                "UPDATE damage_events SET happened_at=happened_at||'.500' WHERE source_offset=4",
                [],
            )
            .unwrap();
        compare();
        assert_eq!(model.stats().seeded, 2);
    }

    #[test]
    fn global_combat_snapshot_returns_active_encounters_without_utc_age_filtering() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute(
            "INSERT INTO damage_encounters(character_name,mob_name,started_at,last_damage_at,total_damage,melee_damage,spell_damage,hit_count,max_hit,outcome,source_file,first_source_offset,last_source_offset)
             VALUES('Test','a test mob','2026-09-06 12:00:00','2026-09-06 12:00:01',10,10,0,1,10,'active','eqlog_Test_P1999Green.txt',2,2)",
            [],
        ).unwrap();
        connection.execute(
            "INSERT INTO damage_received_events(encounter_id,happened_at,attacker_name,target_name,attack_kind,damage,raw_line,source_file,source_offset) VALUES(1,'2026-09-06 12:00:01','a test mob','Test','hit',17,'test line','eqlog_Test_P1999Green.txt',3)",
            [],
        ).unwrap();
        connection.execute_batch("INSERT INTO character_weapon_loadouts(id,character_name,captured_at,primary_weapon_name,secondary_weapon_name,source_file) VALUES(1,'Test','2026-09-06 12:00:00','Alpha Blade','Beta Shield','fixture'),(2,'Test','2026-09-06 12:00:01','Gamma Sword','Beta Shield','fixture');
            INSERT INTO damage_events(encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,source_offset,weapon_loadout_id,attacker_name) VALUES(1,'2026-09-06 12:00:00','melee','hit',3,'fixture','fixture',0,1,'Test'),(1,'2026-09-06 12:00:01','melee','hit',3,'fixture','fixture',1,1,'Test'),(1,'2026-09-06 12:00:01','melee','hit',4,'fixture','fixture',2,2,'Test');").unwrap();
        connection
            .execute_batch(
                "INSERT INTO app_settings(key,value) VALUES('active_character','Test');
             INSERT INTO app_settings(key,value) VALUES('damage_target_character','Test');
             INSERT INTO app_settings(key,value) VALUES('damage_target_encounter_id','1');
             INSERT INTO app_settings(key,value) VALUES('theme','soft-dark');",
            )
            .unwrap();
        drop(connection);

        let status = global_combat_snapshot(&database).unwrap();
        let model = super::LiveCombatModel::new(true);
        let mut cached =
            super::global_combat_snapshot_with_model(&database, true, Some(&model)).unwrap();
        assert_eq!(cached["damageEncounters"][0]["liveChartCached"], true);
        cached["damageEncounters"][0]["liveChartCached"] = json!(false);
        assert_eq!(cached["damageEncounters"], status["damageEncounters"]);
        assert_eq!(model.stats().served, 1);
        // A loadout-only correction changes neither hit count nor damage.
        let connection = database.connect().unwrap();
        connection
            .execute(
                "UPDATE damage_events SET weapon_loadout_id=1 WHERE weapon_loadout_id=2",
                [],
            )
            .unwrap();
        let corrected =
            super::global_combat_snapshot_with_model(&database, true, Some(&model)).unwrap();
        assert_eq!(
            corrected["damageEncounters"][0]["weapons"],
            json!(["Alpha Blade", "Beta Shield"])
        );
        assert_eq!(model.stats().seeded, 2);
        connection
            .execute(
                "UPDATE damage_events SET weapon_loadout_id=2 WHERE source_offset=2",
                [],
            )
            .unwrap();
        drop(connection);
        assert_eq!(status["damageEncounters"].as_array().unwrap().len(), 1);
        assert_eq!(status["damageEncounters"][0]["mobName"], "a test mob");
        assert_eq!(status["preferredTargetCharacter"], "Test");
        assert_eq!(status["preferredTargetEncounterId"], 1);
        assert_eq!(status["theme"], "soft-dark");
        assert_eq!(
            status["damageEncounters"][0]["weapons"],
            json!(["Alpha Blade", "Beta Shield", "Gamma Sword"])
        );
        assert_eq!(status["damageEncounters"][0]["incomingDamage"], 17);
        assert_eq!(status["damageEncounters"][0]["incomingHitCount"], 1);
        assert_eq!(status["damageEncounters"][0]["incomingMaxHit"], 17);
        assert_eq!(
            status["damageEncounters"][0]["damageTargets"][0]["name"],
            "Test"
        );
        assert_eq!(
            status["damageEncounters"][0]["damageTargets"][0]["totalDamage"],
            17
        );
        let compact = global_combat_snapshot_mode(&database, false).unwrap();
        let projected = compact_combat_projection(&status);
        assert_eq!(projected["damageEncounters"], compact["damageEncounters"]);
        assert_eq!(projected["clericHealCalls"], compact["clericHealCalls"]);
        assert_eq!(projected["guildSlowCalls"], compact["guildSlowCalls"]);
        assert!(status["damageEncounters"][0].get("trackedSpells").is_some());
        let full_fight = &status["damageEncounters"][0];
        let compact_fight = &compact["damageEncounters"][0];
        for key in [
            "id",
            "character",
            "mobName",
            "startedAt",
            "lastDamageAt",
            "totalDamage",
            "hitCount",
            "incomingDamage",
            "incomingHitCount",
            "incomingMaxHit",
            "weapons",
            "damageTargets",
        ] {
            assert_eq!(compact_fight[key], full_fight[key], "{key}");
        }
        assert_eq!(
            compact_fight["players"][0]["name"],
            full_fight["players"][0]["name"]
        );
        assert_eq!(
            compact_fight["players"][0]["totalDamage"],
            full_fight["players"][0]["totalDamage"]
        );
        assert_eq!(
            compact_fight["players"][0]["lastDamageAt"],
            full_fight["players"][0]["lastDamageAt"]
        );
        assert!(compact_fight.get("trackedSpells").is_none());
        assert!(compact_fight["players"][0].get("recentDamage12").is_none());
        // Before summary backfill (or after a derived-summary repair), the
        // bounded legacy fallback must expose exactly the same fight.
        let connection = database.connect().unwrap();
        connection
            .execute_batch(
                "DELETE FROM damage_participant_summaries; DELETE FROM damage_target_summaries;",
            )
            .unwrap();
        drop(connection);
        let fallback = global_combat_snapshot(&database).unwrap();
        assert_eq!(fallback["damageEncounters"], status["damageEncounters"]);
    }
    #[test]
    fn global_combat_candidates_match_original_active_or_recent_selection() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        // Recent active encounters occur in both branches. Old active fights
        // still qualify, old closed fights do not. Tied timestamps use ID order.
        connection.execute_batch(
            "WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n<1000)
             INSERT INTO damage_encounters(character_name,mob_name,started_at,last_damage_at,outcome,source_file,first_source_offset,last_source_offset)
             SELECT 'Test','Mob '||n,datetime('now','localtime','-1 day'),
                CASE WHEN n>993 THEN datetime('now','localtime','-5 seconds') ELSE datetime('now','localtime','-1 day') END,
                CASE WHEN n%3=0 THEN 'active' ELSE 'slain' END,'fixture',n,n FROM numbers;"
        ).unwrap();
        let expected = connection.prepare(
            "SELECT id FROM damage_encounters WHERE outcome='active' OR last_damage_at>=datetime('now','localtime','-45 seconds') ORDER BY last_damage_at DESC,id DESC LIMIT 8"
        ).unwrap().query_map([], |row| row.get::<_, i64>(0)).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
        drop(connection);
        let status = global_combat_snapshot(&database).unwrap();
        let actual = status["damageEncounters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }
    #[test]
    fn compound_snapshot_exposes_canonical_ids_for_both_held_split_sources() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO master_items(item_id,item_name,source) VALUES(101,'A Blue Throne','test')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO manual_split_list_items(item_name,item_id) VALUES('Captured alias',101)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO split_loot_items(loot_drop_id,item_name,item_id) VALUES(77,'A Blue Throne',101)",
                [],
            )
            .unwrap();
        drop(connection);
        let value = page_snapshot(&database, "compounds").unwrap();
        let splits = value["splits"].as_array().unwrap();
        assert_eq!(splits.len(), 2);
        assert!(splits.iter().all(|split| split["itemId"] == 101));
    }

    #[test]
    fn compound_save_appends_an_idempotent_normalized_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute("INSERT INTO master_items(item_id,item_name,source) VALUES(100,'Cloak of Confusion','test'),(101,'A Blue Throne','test')",[]).unwrap();
        drop(connection);
        let workspace = json!({
            "projects":[{"id":"project-1","itemId":100,"name":"Cloak of Confusion","note":"raid","status":"building","templates":["Cloak recipe"],"components":[{"id":"component-1","itemId":101,"itemName":"A Blue Throne","required":2,"received":1,"valuePp":12000,"source":"shared","sourceRef":null,"contributors":["Youngman","Vinkledoo"],"note":"first"}]}],
            "templates":[{"id":"template-1","name":"Cloak recipe","itemId":100,"builtIn":false,"components":[{"itemId":101,"itemName":"A Blue Throne","required":2,"valuePp":12000}]}],
            "activeId":"project-1"
        });
        mutate(&database, "compound.save", &json!({"workspace":workspace})).unwrap();
        super::sync_normalized_models(&database).unwrap();
        let connection = database.connect().unwrap();
        let counts:(i64,i64,i64,i64,i64)=connection.query_row(
            "SELECT (SELECT COUNT(*) FROM compound_workspace_snapshots),(SELECT COUNT(*) FROM compound_workspace_projects),(SELECT COUNT(*) FROM compound_workspace_components),(SELECT COUNT(*) FROM compound_workspace_contributors),(SELECT COUNT(*) FROM compound_workspace_templates)",[],
            |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
        ).unwrap();
        assert_eq!(counts, (1, 1, 1, 2, 1));
        let component: (i64, i64, i64) = connection
            .query_row(
                "SELECT item_id,required_count,received_count FROM compound_workspace_components",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(component, (101, 2, 1));
    }
    #[test]
    fn compound_sale_atomically_moves_linked_splits_to_pending_payouts() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        mutate(
            &database,
            "split.add",
            &json!({
                "itemName":"A Blue Throne","looterName":"Holder","payoutValuePp":25000,
                "attendees":["Main","Friend"]
            }),
        )
        .unwrap();
        let connection = database.connect().unwrap();
        let split_id: i64 = connection
            .query_row("SELECT id FROM manual_split_list_items", [], |row| {
                row.get(0)
            })
            .unwrap();
        drop(connection);
        let key = format!("manual:{split_id}");
        let workspace = json!({
            "projects":[{"id":"flowers","itemId":null,"name":"Full Flower Set","note":"","status":"sold",
                "soldAt":"2026-09-13T20:00:00Z","saleValuePp":50000,"saleNote":"Tunnel",
                "templates":[],"components":[{"id":"blue","itemId":null,"itemName":"A Blue Throne",
                    "required":1,"received":1,"valuePp":25000,"source":"split","sourceRef":key,
                    "contributors":["Main","Friend"],"note":""}]}],
            "templates":[],"activeId":"flowers"
        });
        mutate(
            &database,
            "compound.sell",
            &json!({
                "workspace":workspace,"projectName":"Full Flower Set","saleValuePp":50000,
                "note":"Tunnel","sourceSplits":[{"key":key,"valuePp":50000}]
            }),
        )
        .unwrap();
        let connection = database.connect().unwrap();
        let result:(i64,i64,String,i64,i64)=connection.query_row(
            "SELECT (SELECT COUNT(*) FROM manual_split_list_items),COUNT(*),disposition,value_pp,
                    (SELECT COUNT(*) FROM completed_split_members)
             FROM completed_split_items",
            [],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?))
        ).unwrap();
        assert_eq!(result, (0, 1, "sold".into(), 50000, 2));
        let saved: String = connection
            .query_row(
                "SELECT value FROM app_settings WHERE key='compound_workspace'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(saved.contains("\"status\":\"sold\""));
    }
    #[test]
    fn split_lifecycle_snapshots_preserve_each_transition_and_individual_payouts() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO master_items(item_id,item_name,source) VALUES(202,'A White Throne','test')",
                [],
            )
            .unwrap();
        Database::refresh_item_values(&connection).unwrap();
        drop(connection);

        mutate(
            &database,
            "split.add",
            &json!({
                "itemName":"A White Throne",
                "mobName":"a test golem",
                "looterName":"Youngman",
                "payoutValuePp":900,
                "attendees":["Youngman","Posed"]
            }),
        )
        .unwrap();
        let connection = database.connect().unwrap();
        let key: String = connection
            .query_row(
                "SELECT legacy_key FROM split_lifecycle_records ORDER BY snapshot_id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let looted: (String, Option<i64>, i64) = connection
            .query_row(
                "SELECT phase,item_id,value_pp FROM split_lifecycle_records ORDER BY snapshot_id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(looted, ("looted".to_owned(), Some(202), 900));
        drop(connection);

        mutate(
            &database,
            "split.complete",
            &json!({"key":key,"valuePp":900,"disposition":"sold","note":"sold in tunnel"}),
        )
        .unwrap();
        let connection = database.connect().unwrap();
        let history_id: i64 = connection
            .query_row("SELECT id FROM completed_split_items", [], |row| row.get(0))
            .unwrap();
        let pending: String = connection
            .query_row(
                "SELECT phase FROM split_lifecycle_records ORDER BY snapshot_id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, "sold_pending");
        drop(connection);

        mutate(
            &database,
            "history.payout.member.complete",
            &json!({"id":history_id,"memberName":"Youngman"}),
        )
        .unwrap();
        let connection = database.connect().unwrap();
        let latest_snapshot: i64 = connection
            .query_row("SELECT MAX(id) FROM split_lifecycle_snapshots", [], |row| {
                row.get(0)
            })
            .unwrap();
        let paid_members: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM split_lifecycle_participants WHERE snapshot_id=? AND paid_at IS NOT NULL",
                [latest_snapshot],
                |row| row.get(0),
            )
            .unwrap();
        let still_pending: String = connection
            .query_row(
                "SELECT phase FROM split_lifecycle_records WHERE snapshot_id=?",
                [latest_snapshot],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            (paid_members, still_pending),
            (1, "sold_pending".to_owned())
        );
        drop(connection);

        mutate(
            &database,
            "history.payout.member.complete",
            &json!({"id":history_id,"memberName":"Posed"}),
        )
        .unwrap();
        let connection = database.connect().unwrap();
        let snapshot_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM split_lifecycle_snapshots",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let final_phase: String = connection
            .query_row(
                "SELECT phase FROM split_lifecycle_records ORDER BY snapshot_id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let legacy_history_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM completed_split_items", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(snapshot_count, 4);
        assert_eq!(final_phase, "paid");
        assert_eq!(legacy_history_count, 1);
    }

    #[test]
    fn character_profiles_persist_appearance_and_prefer_manual_level_only_when_set() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO inventory_characters(name,source_file,imported_at)
             VALUES('Testtoon','Testtoon-Inventory.txt','2026-09-16 12:00:00')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO activity_level_history(
                happened_at,character_name,level,direction,raw_line,source_file,source_offset
             ) VALUES(
                '2026-09-16 12:01:00','Testtoon',54,'gained','level raw',
                'eqlog_Testtoon_P1999Green.txt',1
             )",
                [],
            )
            .unwrap();
        drop(connection);

        let parsed = page_snapshot(&database, "characters").unwrap();
        assert_eq!(parsed["characterProfiles"][0]["level"], 54);
        assert_eq!(parsed["characterProfiles"][0]["levelSource"], "logs");

        mutate(
            &database,
            "character.profile.save",
            &json!({"character":"Testtoon","race":"ik","gender":"f","classCode":"shm"}),
        )
        .unwrap();
        mutate(
            &database,
            "character.level.save",
            &json!({"character":"Testtoon","level":55}),
        )
        .unwrap();
        let manual = page_snapshot(&database, "characters").unwrap();
        let profile = &manual["characterProfiles"][0];
        assert_eq!(
            (
                profile["race"].as_str(),
                profile["gender"].as_str(),
                profile["classCode"].as_str()
            ),
            (Some("ik"), Some("f"), Some("shm"))
        );
        assert_eq!(profile["level"], 55);
        assert_eq!(profile["parsedLevel"], 54);
        assert_eq!(profile["levelSource"], "manual");

        mutate(
            &database,
            "character.level.save",
            &json!({"character":"Testtoon","level":null}),
        )
        .unwrap();
        let reset = page_snapshot(&database, "characters").unwrap();
        assert_eq!(reset["characterProfiles"][0]["level"], 54);
        assert_eq!(reset["characterProfiles"][0]["levelSource"], "logs");
    }
}
