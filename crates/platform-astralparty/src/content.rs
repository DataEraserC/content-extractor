//! Native Astral Party replay content extractor.
//!
//! Replays are public static protobuf snapshot streams. The parser walks the
//! wire format without a schema, locates Room frames and projects room/player
//! metadata with settlement semantics.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use extractor_core::content::{ContentKind, CredentialUse, ExtractorInfo};
use extractor_core::error::{Error, Result};
use extractor_core::extract::{
    out_path, ContentExtractor, ExtractContext, ExtractFile, ExtractInput, ExtractResult,
    ExtractSource,
};

const REPLAY_HOST_CN: &str = "https://sereplaycn.feimogames.com/prod/";
const REPLAY_HOST_INTL: &str = "https://sereplayjp.feimogames.com/prod/";
const UA: &str = "Mozilla/5.0";

fn map_name(id: u64) -> String {
    match id {
        81005 => "龙宫游乐园（旧）".to_string(),
        81007 => "梦想号-上层甲板".to_string(),
        82007 => "星趴·梦想号".to_string(),
        82008 => "御魂庆典".to_string(),
        82010 => "水乡古镇".to_string(),
        82012 => "魔法学院".to_string(),
        82013 => "龙宫游乐园".to_string(),
        82014 => "幽魂暗巷".to_string(),
        82015 => "园林中庭".to_string(),
        82016 => "异变图书馆".to_string(),
        82017 => "森秋幻境".to_string(),
        83001 => "海选赛运动场".to_string(),
        83002 => "淘汰赛运动场".to_string(),
        83003 => "决赛大赛场".to_string(),
        0 => String::new(),
        other => format!("地图{other}"),
    }
}

fn mode_name(id: u64) -> String {
    match id {
        1 => "标准对战".to_string(),
        2 | 4 => "合作挑战".to_string(),
        3 => "限时玩法".to_string(),
        0 => String::new(),
        other => format!("模式{other}"),
    }
}

const COND_FIELDS: &[(u32, &str)] = &[
    (1, "kill_count"),
    (2, "total_damage"),
    (3, "pk_damage_max"),
    (4, "total_die"),
    (5, "total_injured"),
    (13, "gold"),
    (14, "kill_thief"),
    (20, "transfer_gold"),
    (21, "init_gold"),
    (23, "kill_pve_monster"),
    (24, "treatment_score"),
    (25, "move_point"),
    (26, "dice_six_count"),
    (27, "final_kill_boss"),
    (28, "self_die"),
];

/// The replay descriptor.
#[must_use]
pub fn descriptors() -> Vec<ExtractorInfo> {
    vec![ExtractorInfo::new(
        "astralparty.replay",
        "astralparty",
        "吉星派对对局回放文件",
        ContentKind::Replay,
        vec!["feimogames.com/prod/"],
        CredentialUse::None,
    )
    .with_metadata_keys(vec![
        "region", "room_id", "room_name", "map_id", "map_name", "mode",
        "round", "state", "frame_count", "started_at", "players",
    ])]
}

/// Native implementation for the replay descriptor.
#[must_use]
pub fn implementations() -> Vec<Arc<dyn ContentExtractor>> {
    vec![Arc::new(ReplayExtractor)]
}

/// Whether `id` is a syntactically valid replay id (16 digits).
#[must_use]
pub fn is_replay_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_digit())
}

/// The CDN URL for one replay id and region.
#[must_use]
pub fn replay_url(id: &str, region: &str) -> String {
    let base = if region == "intl" { REPLAY_HOST_INTL } else { REPLAY_HOST_CN };
    format!("{base}{id}")
}

#[derive(Debug, Clone)]
pub enum PbValue {
    Number(u64),
    Bytes(Vec<u8>),
}

fn read_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    while pos < buf.len() && shift < 64 {
        let byte = buf[pos];
        value |= u64::from(byte & 0x7f) << shift;
        pos += 1;
        if byte < 128 {
            return Some((value, pos));
        }
        shift += 7;
    }
    None
}

fn pb_field(tag: u64) -> (u32, u64) {
    ((tag >> 3) as u32, tag & 7)
}

/// Parse a protobuf message without a schema.
#[must_use]
pub fn pb_parse(buf: &[u8]) -> HashMap<u32, Vec<PbValue>> {
    let mut out: HashMap<u32, Vec<PbValue>> = HashMap::new();
    let mut i = 0usize;
    let n = buf.len();
    while i + 1 < n {
        let Some((tag, after_tag)) = read_varint(buf, i) else { break };
        let (field, wire) = pb_field(tag);
        if field == 0 || field > 5000 {
            i = after_tag;
            continue;
        }
        if wire == 0 {
            let Some((value, next)) = read_varint(buf, after_tag) else { break };
            out.entry(field).or_default().push(PbValue::Number(value));
            i = next;
        } else if wire == 2 {
            let Some((len, next)) = read_varint(buf, after_tag) else { break };
            let len = len as usize;
            if next + len > n {
                i = after_tag;
                continue;
            }
            out.entry(field)
                .or_default()
                .push(PbValue::Bytes(buf[next..next + len].to_vec()));
            i = next + len;
        } else if wire == 5 {
            if after_tag + 4 > n {
                break;
            }
            let value = u32::from_le_bytes([
                buf[after_tag],
                buf[after_tag + 1],
                buf[after_tag + 2],
                buf[after_tag + 3],
            ]) as u64;
            out.entry(field).or_default().push(PbValue::Number(value));
            i = after_tag + 4;
        } else if wire == 1 {
            if after_tag + 8 > n {
                break;
            }
            let value = u64::from_le_bytes([
                buf[after_tag],
                buf[after_tag + 1],
                buf[after_tag + 2],
                buf[after_tag + 3],
                buf[after_tag + 4],
                buf[after_tag + 5],
                buf[after_tag + 6],
                buf[after_tag + 7],
            ]);
            out.entry(field).or_default().push(PbValue::Number(value));
            i = after_tag + 8;
        } else {
            i = after_tag;
        }
    }
    out
}

fn pb_int(fields: &HashMap<u32, Vec<PbValue>>, key: u32, fallback: u64) -> u64 {
    fields
        .get(&key)
        .and_then(|values| values.first())
        .and_then(|value| match value {
            PbValue::Number(number) => Some(*number),
            PbValue::Bytes(_) => None,
        })
        .unwrap_or(fallback)
}

fn pb_str(fields: &HashMap<u32, Vec<PbValue>>, key: u32) -> String {
    fields
        .get(&key)
        .and_then(|values| values.first())
        .and_then(|value| match value {
            PbValue::Bytes(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
            PbValue::Number(_) => None,
        })
        .unwrap_or_default()
}

fn pb_bytes<'a>(fields: &'a HashMap<u32, Vec<PbValue>>, key: u32) -> Option<&'a [u8]> {
    fields
        .get(&key)
        .and_then(|values| values.first())
        .and_then(|value| match value {
            PbValue::Bytes(bytes) => Some(bytes.as_slice()),
            PbValue::Number(_) => None,
        })
}

/// Locate Room frame starts: `09 <roomid fixed64 LE> 12` occurrences.
#[must_use]
pub fn room_starts(data: &[u8], replay_id: Option<&str>) -> Vec<usize> {
    let mut key: Option<[u8; 8]> = None;
    if let Some(id) = replay_id.and_then(|value| value.parse::<f64>().ok()) {
        if id.is_finite() && id >= 0.0 {
            let room = (id % 1_000_000.0) as u64;
            let bytes = room.to_le_bytes();
            let mut pattern = Vec::with_capacity(10);
            pattern.push(0x09);
            pattern.extend_from_slice(&bytes);
            pattern.push(0x12);
            if data.windows(pattern.len()).any(|window| window == pattern.as_slice()) {
                key = Some(bytes);
            }
        }
    }
    if key.is_none() {
        let mut i = 0usize;
        while i + 11 < data.len() {
            if data[i] == 0x09 && data[i + 9] == 0x12 {
                let len = data[i + 10] as usize;
                if (1..=64).contains(&len)
                    && i + 11 + len < data.len()
                    && !data[i + 11..i + 11 + len].contains(&0)
                {
                    let mut bytes = [0u8; 8];
                    bytes.copy_from_slice(&data[i + 1..i + 9]);
                    key = Some(bytes);
                    break;
                }
            }
            i += 1;
        }
    }
    let Some(key) = key else { return Vec::new() };
    let mut pattern = Vec::with_capacity(10);
    pattern.push(0x09);
    pattern.extend_from_slice(&key);
    pattern.push(0x12);
    let mut starts = Vec::new();
    if data.len() < pattern.len() {
        return starts;
    }
    for at in 0..=data.len() - pattern.len() {
        if &data[at..at + pattern.len()] == pattern.as_slice() {
            starts.push(at);
        }
    }
    starts
}

fn frame_length_at(data: &[u8], start: usize) -> Option<usize> {
    for back in [3usize, 2, 1, 4, 5] {
        if start < back {
            continue;
        }
        let pos = start - back;
        if pos >= 1 && data.get(pos) == Some(&0x12) {
            if let Some((len, after)) = read_varint(data, pos + 1) {
                if len != 0 && after == start {
                    return Some(len as usize);
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct PlayerRecord {
    uid: u64,
    nick: String,
    hero_id: u64,
    skin: u64,
    gold: u64,
    stats: Map<String, Value>,
}

fn player_of(segment: &[u8]) -> Option<PlayerRecord> {
    let player = pb_parse(segment);
    let uid = pb_int(&player, 1, 0);
    if uid == 0 {
        return None;
    }
    let hero = pb_bytes(&player, 10).map(pb_parse).unwrap_or_default();
    let cond = pb_bytes(&hero, 47).map(pb_parse).unwrap_or_default();
    let mut stats = Map::new();
    for (field, name) in COND_FIELDS {
        if let Some(PbValue::Number(value)) =
            cond.get(field).and_then(|values| values.first())
        {
            stats.insert((*name).to_string(), Value::from(*value));
        }
    }
    Some(PlayerRecord {
        uid,
        nick: pb_str(&player, 2),
        hero_id: pb_int(&hero, 2, 0),
        skin: pb_int(&hero, 46, 0),
        gold: pb_int(&hero, 7, 0),
        stats,
    })
}

/// Result of replay parsing: metadata plus the player list.
#[derive(Debug, Clone)]
pub struct ParsedReplay {
    pub metadata: Map<String, Value>,
    pub players: Vec<Value>,
}

fn frame_fields(data: &[u8], start: usize) -> HashMap<u32, Vec<PbValue>> {
    if let Some(len) = frame_length_at(data, start) {
        let end = (start + len).min(data.len());
        pb_parse(&data[start..end])
    } else if start + 9 <= data.len() {
        pb_parse(&data[start + 9..])
    } else {
        HashMap::new()
    }
}

/// Parse a replay file into structured metadata.
pub fn parse_replay(data: &[u8], replay_id: Option<&str>) -> Result<ParsedReplay> {
    let starts = room_starts(data, replay_id);
    if starts.is_empty() {
        return Err(Error::http(
            "no Room frames found — this does not look like an Astral Party replay",
        ));
    }
    let mut head: Option<HashMap<u32, Vec<PbValue>>> = None;
    for &start in &starts {
        if frame_length_at(data, start).is_none() {
            continue;
        }
        let fields = frame_fields(data, start);
        if fields.get(&9).is_some_and(|values| !values.is_empty()) {
            head = Some(fields);
            break;
        }
    }
    let head_fields = head.unwrap_or_else(|| frame_fields(data, starts[0]));
    let map_id = pb_int(&head_fields, 5, 0);
    let create_time = pb_int(&head_fields, 7, 0);
    let start_time = pb_int(&head_fields, 30, 0);
    let mut map_type = pb_int(&head_fields, 36, 0);
    let mut merged: Vec<PlayerRecord> = Vec::new();
    let mut last_round = 0u64;
    let mut last_state = 0u64;
    for &start in starts.iter().rev().take(12) {
        let fields = frame_fields(data, start);
        last_round = last_round.max(pb_int(&fields, 14, 0));
        let state = pb_int(&fields, 11, 0);
        if state != 0 {
            last_state = state;
        }
        if map_type == 0 {
            map_type = pb_int(&fields, 36, 0);
        }
        if let Some(segments) = fields.get(&9) {
            for segment in segments {
                let PbValue::Bytes(bytes) = segment else { continue };
                let Some(player) = player_of(bytes) else { continue };
                let position = merged.iter().position(|entry| entry.uid == player.uid);
                let current = if let Some(position) = position {
                    &mut merged[position]
                } else {
                    merged.push(PlayerRecord {
                        uid: player.uid,
                        nick: String::new(),
                        hero_id: 0,
                        skin: 0,
                        gold: 0,
                        stats: Map::new(),
                    });
                    merged.last_mut().unwrap()
                };
                if !player.nick.is_empty() && current.nick.is_empty() {
                    current.nick = player.nick;
                }
                if player.hero_id != 0 {
                    current.hero_id = player.hero_id;
                }
                if player.skin != 0 {
                    current.skin = player.skin;
                }
                if player.gold != 0 {
                    current.gold = player.gold;
                }
                if !player.stats.is_empty() && current.stats.is_empty() {
                    current.stats = player.stats;
                }
            }
        }
        if !merged.is_empty() && merged.iter().all(|player| !player.stats.is_empty()) {
            break;
        }
    }
    let room_name = pb_str(&head_fields, 2);
    let mut players = Vec::new();
    for player in merged {
        let mut stats = player.stats;
        let kills = stats.get("kill_count").and_then(Value::as_u64).unwrap_or(0)
            + stats.get("kill_pve_monster").and_then(Value::as_u64).unwrap_or(0)
            + stats.get("kill_thief").and_then(Value::as_u64).unwrap_or(0);
        stats.insert("kills".to_string(), Value::from(kills));
        if let Some(gold) = stats.get("gold").and_then(Value::as_u64) {
            let init_gold = stats.get("init_gold").and_then(Value::as_u64).unwrap_or(0);
            stats.insert("gold_total".to_string(), Value::from(gold + init_gold));
        }
        let mut record = Map::new();
        record.insert("uid".to_string(), Value::from(player.uid));
        record.insert("nick".to_string(), Value::String(player.nick));
        record.insert("hero_id".to_string(), Value::from(player.hero_id));
        record.insert("skin".to_string(), Value::from(player.skin));
        record.insert("gold".to_string(), Value::from(player.gold));
        record.insert("stats".to_string(), Value::Object(stats));
        players.push(Value::Object(record));
    }
    let mut metadata = Map::new();
    if let Some(id) = replay_id {
        metadata.insert("id".to_string(), Value::String(id.to_string()));
    }
    let title = match replay_id {
        Some(id) if !id.is_empty() => format!("吉星派对回放 {id}"),
        _ => "吉星派对回放".to_string(),
    };
    metadata.insert("title".to_string(), Value::String(title));
    metadata.insert("room_id".to_string(), Value::from(pb_int(&head_fields, 1, 0)));
    if !room_name.is_empty() {
        metadata.insert("room_name".to_string(), Value::String(room_name));
    }
    metadata.insert("map_id".to_string(), Value::from(map_id));
    if !map_name(map_id).is_empty() {
        metadata.insert("map_name".to_string(), Value::String(map_name(map_id)));
    }
    if !mode_name(map_type).is_empty() {
        metadata.insert("mode".to_string(), Value::String(mode_name(map_type)));
    }
    metadata.insert("round".to_string(), Value::from(last_round));
    metadata.insert("state".to_string(), Value::from(last_state));
    if create_time != 0 {
        metadata.insert("created_at".to_string(), Value::from(create_time));
    }
    if start_time != 0 {
        metadata.insert("started_at".to_string(), Value::from(start_time));
    }
    metadata.insert("frame_count".to_string(), Value::from(starts.len()));
    metadata.insert("players".to_string(), Value::Array(players.clone()));
    Ok(ParsedReplay { metadata, players })
}

fn parse_url_replay(url: &str) -> Option<(String, String)> {
    let lower = url.to_ascii_lowercase();
    for (host, region) in [
        ("sereplaycn.feimogames.com/prod/", "cn"),
        ("sereplayjp.feimogames.com/prod/", "intl"),
    ] {
        if let Some(at) = lower.find(host) {
            let rest = &url[at + host.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if is_replay_id(&digits) {
                return Some((digits, region.to_string()));
            }
        }
    }
    None
}

struct ReplayExtractor;

impl ContentExtractor for ReplayExtractor {
    fn descriptor(&self) -> ExtractorInfo {
        descriptors()[0].clone()
    }

    fn extract(&self, input: &ExtractInput, ctx: &dyn ExtractContext) -> Result<ExtractResult> {
        let mut id = input.id.trim().to_string();
        let mut region = input
            .option_str("region")
            .filter(|value| !value.is_empty())
            .unwrap_or("cn")
            .to_string();
        let url = input.url.trim();
        if !is_replay_id(&id) && !url.is_empty() {
            if let Some((parsed_id, parsed_region)) = parse_url_replay(url) {
                id = parsed_id;
                region = parsed_region;
            }
        }
        if !is_replay_id(&id) {
            return Err(Error::channel(format!(
                "a replay id must be 16 digits (unix seconds + room number): {}",
                &id.chars().take(40).collect::<String>()
            )));
        }
        if region != "cn" && region != "intl" {
            return Err(Error::channel(format!("region must be cn or intl: {region}")));
        }
        let source_url = replay_url(&id, &region);
        let headers: Vec<(&str, &str)> = vec![("user-agent", UA)];
        let response = ctx
            .fetch(&source_url, &headers)
            .map_err(|error| Error::http(format!("replay download failed ({source_url}): {error}")))?;
        if response.status == 404 {
            return Err(Error::http(format!(
                "replay {id} not found on the {region} server (404) — ids are region-specific; try params.region='{}'",
                if region == "cn" { "intl" } else { "cn" }
            )));
        }
        if !response.ok() {
            return Err(Error::http(format!(
                "replay download failed ({source_url}): HTTP {}",
                response.status
            )));
        }
        let data = response.body;
        if data.len() < 2000 {
            return Err(Error::http(format!(
                "replay {id} response is too small ({} bytes) — not a replay file",
                data.len()
            )));
        }
        let mut parsed = parse_replay(&data, Some(&id))?;
        parsed.metadata.insert("url".to_string(), Value::String(source_url.clone()));
        parsed.metadata.insert("region".to_string(), Value::String(region));
        let bin_path = out_path(ctx, &format!("{id}.bin"));
        let meta_path = out_path(ctx, &format!("{id}.meta.json"));
        ctx.write_file(&bin_path, &data)?;
        let payload = json!({
            "kind": "replay",
            "source": { "extractor": "astralparty.replay", "id": id, "url": source_url },
            "metadata": parsed.metadata,
        });
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|error| Error::other(format!("cannot encode metadata sidecar: {error}")))?;
        ctx.write_file(&meta_path, &bytes)?;
        let files = vec![
            ExtractFile {
                path: bin_path.display().to_string(),
                role: "replay".to_string(),
                bytes: Some(data.len() as u64),
            },
            ExtractFile {
                path: meta_path.display().to_string(),
                role: "metadata".to_string(),
                bytes: None,
            },
        ];
        let source = ExtractSource {
            extractor: "astralparty.replay".to_string(),
            platform: "astralparty".to_string(),
            id: Some(id),
            url: Some(source_url),
        };
        Ok(ExtractResult::new(ContentKind::Replay, source, files, parsed.metadata).with_extra(json!({})))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while value >= 128 {
            out.push((value as u8 & 0x7f) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    fn number_field(field_num: u64, value: u64) -> Vec<u8> {
        let mut out = varint(field_num << 3);
        out.extend_from_slice(&varint(value));
        out
    }

    fn bytes_field(field_num: u64, value: &[u8]) -> Vec<u8> {
        let mut out = varint((field_num << 3) | 2);
        out.extend_from_slice(&varint(value.len() as u64));
        out.extend_from_slice(value);
        out
    }

    fn fixed64_field(field_num: u64, value: u64) -> Vec<u8> {
        let mut out = varint((field_num << 3) | 1);
        out.extend_from_slice(&value.to_le_bytes());
        out
    }

    fn fixed32_field(field_num: u64, value: u32) -> Vec<u8> {
        let mut out = varint((field_num << 3) | 5);
        out.extend_from_slice(&value.to_le_bytes());
        out
    }

    struct PlayerFixture<'a> {
        uid: u64,
        nick: &'a str,
        hero_id: u64,
        gold: u64,
        skin: u64,
        stats: &'a [(u64, u64)],
    }

    fn room_frame(room_id: u64, map_id: u32, create_time: u64, round: u64, state: u64, map_type: u64, players: &[PlayerFixture<'_>]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&fixed64_field(1, room_id));
        body.extend_from_slice(&bytes_field(2, b"match"));
        body.extend_from_slice(&fixed32_field(5, map_id));
        body.extend_from_slice(&number_field(7, create_time));
        body.extend_from_slice(&number_field(11, state));
        body.extend_from_slice(&number_field(14, round));
        body.extend_from_slice(&number_field(36, map_type));
        for player in players {
            let mut cond = Vec::new();
            for (key, value) in player.stats {
                cond.extend_from_slice(&number_field(*key, *value));
            }
            let mut hero = Vec::new();
            hero.extend_from_slice(&number_field(2, player.hero_id));
            hero.extend_from_slice(&number_field(7, player.gold));
            hero.extend_from_slice(&number_field(46, player.skin));
            hero.extend_from_slice(&bytes_field(47, &cond));
            let mut seg = Vec::new();
            seg.extend_from_slice(&number_field(1, player.uid));
            seg.extend_from_slice(&bytes_field(2, player.nick.as_bytes()));
            seg.extend_from_slice(&bytes_field(10, &hero));
            body.extend_from_slice(&bytes_field(9, &seg));
        }
        let mut frame = vec![0x12];
        frame.extend_from_slice(&varint(body.len() as u64));
        frame.extend_from_slice(&body);
        frame
    }

    #[test]
    fn replay_ids_and_urls() {
        assert!(is_replay_id("1795093645690603"));
        assert!(!is_replay_id("179509364569060"));
        assert!(!is_replay_id("17950936456906030"));
        assert!(!is_replay_id("179509364569060a"));
        assert_eq!(replay_url("1795093645690603", "cn"), "https://sereplaycn.feimogames.com/prod/1795093645690603");
        assert_eq!(replay_url("1795093645690603", "intl"), "https://sereplayjp.feimogames.com/prod/1795093645690603");
    }

    #[test]
    fn pb_parse_reads_wire_types_and_survives_torn_tail() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&number_field(1, 300));
        buf.extend_from_slice(&bytes_field(2, b"match"));
        buf.extend_from_slice(&fixed32_field(5, 82017));
        buf.extend_from_slice(&fixed64_field(9, 690603));
        let parsed = pb_parse(&buf);
        assert!(matches!(parsed[&1][0], PbValue::Number(300)));
        assert!(matches!(&parsed[&2][0], PbValue::Bytes(bytes) if bytes == b"match"));
        assert!(matches!(parsed[&5][0], PbValue::Number(82017)));
        assert!(matches!(parsed[&9][0], PbValue::Number(690603)));
        buf.extend_from_slice(&[0xff, 0xff, 0xff]);
        let parsed = pb_parse(&buf);
        assert!(matches!(parsed[&1][0], PbValue::Number(300)));
    }

    #[test]
    fn synthetic_two_frame_replay_merges_final_stats() {
        let rid: u64 = 1_795_093_645_690_603;
        let room_id = rid % 1_000_000;
        let early = room_frame(room_id, 82017, 1795093616, 1, 10, 4, &[
            PlayerFixture { uid: 111, nick: "甲", hero_id: 124, gold: 0, skin: 0, stats: &[(1, 0), (2, 10), (13, 5), (21, 12)] },
            PlayerFixture { uid: 222, nick: "乙", hero_id: 108, gold: 0, skin: 0, stats: &[] },
        ]);
        let late = room_frame(room_id, 82017, 1795093616, 7, 30, 4, &[
            PlayerFixture { uid: 111, nick: "甲", hero_id: 124, gold: 0, skin: 0, stats: &[] },
            PlayerFixture { uid: 222, nick: "乙", hero_id: 108, gold: 0, skin: 0, stats: &[(1, 1), (2, 104), (13, 84), (21, 12), (23, 4), (27, 1)] },
        ]);
        let mut data = vec![0x04, 0x10, 0, 0, 0, 0x57];
        data.extend_from_slice(&early);
        data.extend_from_slice(&late);
        assert_eq!(room_starts(&data, Some("1795093645690603")).len(), 2);
        let parsed = parse_replay(&data, Some("1795093645690603")).unwrap();
        let metadata = parsed.metadata;
        assert_eq!(metadata["id"], json!("1795093645690603"));
        assert_eq!(metadata["room_id"], json!(room_id));
        assert_eq!(metadata["map_id"], json!(82017));
        assert_eq!(metadata["map_name"], json!("森秋幻境"));
        assert_eq!(metadata["mode"], json!("合作挑战"));
        assert_eq!(metadata["round"], json!(7));
        assert_eq!(metadata["created_at"], json!(1795093616));
        let players = metadata["players"].as_array().unwrap();
        assert_eq!(players.len(), 2);
        let p111 = players.iter().find(|p| p["uid"] == json!(111)).unwrap();
        let p222 = players.iter().find(|p| p["uid"] == json!(222)).unwrap();
        assert_eq!(p111["nick"], json!("甲"));
        assert_eq!(p111["stats"]["total_damage"], json!(10));
        assert_eq!(p111["stats"]["gold_total"], json!(17));
        assert_eq!(p222["stats"]["kills"], json!(5));
        assert_eq!(p222["stats"]["final_kill_boss"], json!(1));
        assert!(parse_replay(b"this is not a replay at all", Some("1795093645690603")).unwrap_err().to_string().contains("no Room frames"));
    }
}
