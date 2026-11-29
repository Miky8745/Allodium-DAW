//! Minimal SFZ parser — the subset Bloom plays. Ported from
//! Allodium-tauri's `instrument/sfz.ts`, including its own doc comments
//! on each field (see `docs/stage-11-plugin-system.md` for the supported-
//! opcode list). Unknown opcodes are kept in `opcodes` but otherwise
//! ignored, so a richer SFZ still loads and plays its mapping.
//!
//! Hand-rolled tokenizer rather than pulling in a `regex` crate: the
//! format this subset needs (headers, `key=value` runs, `#define`) is
//! simple enough to scan directly, and SFZ parsing isn't hot-path code.

use std::collections::HashMap;

#[derive(Clone, Debug)]
pub enum SfzLoop {
    Explicit { start: f64, end: f64 },
    /// Loop the entire file (`loop_continuous`/`loop_sustain` with no
    /// usable `loop_start`/`loop_end`).
    Whole,
}

#[derive(Clone, Debug)]
pub struct SfzRegion {
    /// Data-relative path, already resolved against the `.sfz`'s folder.
    pub sample: String,
    /// MIDI numbers (SFZ convention: c4 = 60 = Allodium's C5).
    pub lokey: i32,
    pub hikey: i32,
    pub keycenter: i32,
    /// `1..127`.
    pub lovel: f64,
    pub hivel: f64,
    /// Cents (`tune` + `transpose * 100`).
    pub tune: f64,
    /// dB.
    pub volume: f64,
    /// `-100..100`.
    pub pan: f64,
    /// `loop_mode=one_shot`: ignores note length, rings out.
    pub one_shot: bool,
    /// Sample frames, source rate.
    pub loop_: Option<SfzLoop>,
    /// Start offset, sample frames (source rate).
    pub offset: f64,
    /// Index of the `<group>` it belongs to (round-robin counter key).
    pub group: u32,
    pub seq_length: u32,
    pub seq_position: u32,
    pub lorand: f64,
    pub hirand: f64,
    /// Cents per key (100 = normal; 0 = fixed pitch, e.g. drums).
    pub pitch_keytrack: f64,
    /// `0..1` — how much velocity affects loudness (1 = fully).
    pub amp_veltrack: f64,
    /// Velocity crossfades (`xfin_`/`xfout_lovel`/`hivel`), `1..127`.
    pub xfin: Option<(f64, f64)>,
    pub xfout: Option<(f64, f64)>,
    /// The region only plays while the last switch key pressed (within
    /// the group's `sw_lokey..sw_hikey`) is `sw_last`; `None` = always.
    pub sw_last: Option<i32>,
    /// Effective (inherited) opcodes, for envelope/filter/macro lookups.
    pub opcodes: HashMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct SfzControl {
    pub cc: u32,
    pub label: String,
    /// Default, `0..1` (`set_ccN / 127`).
    pub value: f64,
}

#[derive(Clone, Debug)]
pub struct SfzKeyswitches {
    /// Keys `lo..hi` are switches, not notes.
    pub lo: i32,
    pub hi: i32,
    /// `sw_default`.
    pub initial: i32,
    pub labels: HashMap<i32, String>,
}

#[derive(Clone, Debug)]
pub struct SfzInstrument {
    pub path: String,
    pub name: String,
    pub regions: Vec<SfzRegion>,
    pub keyswitches: Option<SfzKeyswitches>,
    /// Labeled CCs, in CC order — these become the macro knobs.
    pub controls: Vec<SfzControl>,
}

fn note_offset(c: char) -> Option<i32> {
    match c {
        'c' => Some(0),
        'd' => Some(2),
        'e' => Some(4),
        'f' => Some(5),
        'g' => Some(7),
        'a' => Some(9),
        'b' => Some(11),
        _ => None,
    }
}

/// "60", "c4", "c#4", "db4", "C-1" → MIDI number (c4 = 60). `NaN` (via
/// `f64::NAN` cast) if unparsable — callers check `is_finite()`.
pub fn parse_sfz_key(raw: &str) -> Option<i32> {
    let v = raw.trim();
    if let Ok(n) = v.parse::<i32>() {
        return Some(n);
    }
    let mut chars = v.chars();
    let letter = chars.next()?.to_ascii_lowercase();
    let base = note_offset(letter)?;
    let rest: String = chars.collect();
    let (acc, octave_str) = if let Some(stripped) = rest.strip_prefix('#') {
        (1, stripped)
    } else if let Some(stripped) = rest.strip_prefix('b') {
        (-1, stripped)
    } else {
        (0, rest.as_str())
    };
    let octave: i32 = octave_str.parse().ok()?;
    Some(base + acc + (octave + 1) * 12)
}

/// Joins and normalizes `"a/b" + "../c/d.wav"` → `"a/c/d.wav"`. Returns
/// `None` if the result would escape the data root.
pub fn resolve_path(base_dir: &str, rel: &str) -> Option<String> {
    let joined = if base_dir.is_empty() { rel.to_string() } else { format!("{base_dir}/{rel}") };
    let normalized = joined.replace('\\', "/");
    let mut out: Vec<&str> = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if out.is_empty() {
                return None;
            }
            out.pop();
        } else {
            out.push(part);
        }
    }
    Some(out.join("/"))
}

fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(c2) = chars.next() {
                if c2 == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            while let Some(&c2) = chars.peek() {
                if c2 == '\n' {
                    break;
                }
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    out
}

enum Tok {
    Header(String),
    Op(String, String),
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Tokenizes one line: an opcode's value runs until the next opcode or
/// header on the same line, which is what lets `sample=` contain spaces.
fn tokenize_line(line: &str, tokens: &mut Vec<Tok>) {
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    // (start, end-of-match-text, is_header) — mirrors the JS tokenizer's
    // single regex pass over the line.
    let mut matches: Vec<(usize, usize, bool)> = Vec::new();
    let mut i = 0;
    while i < n {
        if chars[i] == '<' {
            if let Some(close) = (i + 1..n).find(|&j| chars[j] == '>') {
                matches.push((i, close + 1, true));
                i = close + 1;
                continue;
            }
        }
        if is_ident_char(chars[i]) {
            let start = i;
            let mut j = i;
            while j < n && is_ident_char(chars[j]) {
                j += 1;
            }
            if j < n && chars[j] == '=' {
                matches.push((start, j + 1, false));
                i = j + 1;
                continue;
            }
            i = j.max(i + 1);
            continue;
        }
        i += 1;
    }
    for (idx, &(start, end, is_header)) in matches.iter().enumerate() {
        if is_header {
            let name: String = chars[start + 1..end - 1].iter().collect::<String>().to_lowercase();
            tokens.push(Tok::Header(name));
        } else {
            let key: String = chars[start..end - 1].iter().collect::<String>().to_lowercase();
            let value_end = matches.get(idx + 1).map(|m| m.0).unwrap_or(n);
            let value: String = chars[end..value_end].iter().collect::<String>().trim().to_string();
            tokens.push(Tok::Op(key, value));
        }
    }
}

fn tokenize(text: &str) -> Vec<Tok> {
    let mut tokens = Vec::new();
    let mut defines: Vec<(String, String)> = Vec::new();
    for raw_line in strip_comments(text).lines() {
        let trimmed = raw_line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("#define") {
            let rest = rest.trim_start();
            if let Some(sp) = rest.find(char::is_whitespace) {
                let name = rest[..sp].to_string();
                let value = rest[sp..].trim().to_string();
                defines.push((name, value));
            }
            continue;
        }
        if trimmed.starts_with('#') {
            continue; // #include etc. — unsupported
        }
        let mut line = raw_line.to_string();
        for (k, v) in &defines {
            line = line.replace(k.as_str(), v.as_str());
        }
        tokenize_line(&line, &mut tokens);
    }
    tokens
}

fn to_num(ops: &HashMap<String, String>, key: &str, fallback: f64) -> f64 {
    ops.get(key).and_then(|v| v.trim().parse::<f64>().ok()).filter(|n| n.is_finite()).unwrap_or(fallback)
}

fn to_key(ops: &HashMap<String, String>, key: &str, fallback: i32) -> i32 {
    ops.get(key).and_then(|v| parse_sfz_key(v)).unwrap_or(fallback)
}

fn build_region(ops: &HashMap<String, String>, base_dir: &str, group: u32) -> Option<SfzRegion> {
    let sample_op = ops.get("sample")?;
    if let Some(trigger) = ops.get("trigger") {
        if trigger != "attack" {
            return None;
        }
    }
    let default_path = ops.get("default_path").cloned().unwrap_or_default();
    let sample = resolve_path(base_dir, &format!("{default_path}{sample_op}"))?;

    let explicit_key = ops.get("key").and_then(|v| parse_sfz_key(v));
    let lokey = explicit_key.unwrap_or_else(|| to_key(ops, "lokey", 0));
    let hikey = explicit_key.unwrap_or_else(|| to_key(ops, "hikey", 127));
    let keycenter = ops.get("pitch_keycenter").and_then(|v| parse_sfz_key(v)).unwrap_or(explicit_key.unwrap_or(60));

    let loop_mode = ops.get("loop_mode").map(String::as_str).unwrap_or("");
    let looping = loop_mode == "loop_continuous" || loop_mode == "loop_sustain";
    let loop_start = ops.get("loop_start").or_else(|| ops.get("loopstart")).and_then(|v| v.parse::<f64>().ok());
    let loop_end = ops.get("loop_end").or_else(|| ops.get("loopend")).and_then(|v| v.parse::<f64>().ok());
    let loop_ = if !looping {
        None
    } else {
        match (loop_start, loop_end) {
            (Some(s), Some(e)) if e > s => Some(SfzLoop::Explicit { start: s, end: e }),
            _ => Some(SfzLoop::Whole),
        }
    };

    let xfin = ops.get("xfin_hivel").map(|_| (to_num(ops, "xfin_lovel", 0.0), to_num(ops, "xfin_hivel", 0.0)));
    let xfout = ops.get("xfout_lovel").map(|_| (to_num(ops, "xfout_lovel", 127.0), to_num(ops, "xfout_hivel", 127.0)));

    Some(SfzRegion {
        sample,
        lokey,
        hikey,
        keycenter,
        lovel: to_num(ops, "lovel", 1.0),
        hivel: to_num(ops, "hivel", 127.0),
        tune: to_num(ops, "tune", 0.0) + to_num(ops, "transpose", 0.0) * 100.0,
        volume: to_num(ops, "volume", 0.0),
        pan: to_num(ops, "pan", 0.0),
        one_shot: loop_mode == "one_shot",
        loop_,
        offset: to_num(ops, "offset", 0.0),
        group,
        seq_length: (to_num(ops, "seq_length", 1.0).max(1.0)) as u32,
        seq_position: (to_num(ops, "seq_position", 1.0).max(1.0)) as u32,
        lorand: to_num(ops, "lorand", 0.0),
        hirand: to_num(ops, "hirand", 1.0),
        pitch_keytrack: to_num(ops, "pitch_keytrack", 100.0),
        amp_veltrack: (to_num(ops, "amp_veltrack", 100.0) / 100.0).clamp(0.0, 1.0),
        xfin,
        xfout,
        sw_last: ops.get("sw_last").and_then(|v| parse_sfz_key(v)),
        opcodes: ops.clone(),
    })
}

pub fn preset_name_from_path(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.strip_suffix(".sfz").or_else(|| base.strip_suffix(".SFZ")).unwrap_or(base).to_string()
}

fn merge(layers: &[&HashMap<String, String>]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for layer in layers {
        for (k, v) in layer.iter() {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// `path` is the `.sfz`'s data-relative path; sample paths resolve
/// against its folder.
pub fn parse_sfz(text: &str, path: &str) -> SfzInstrument {
    let base_dir = path.rfind('/').map(|i| &path[..i]).unwrap_or("").to_string();

    let mut control: HashMap<String, String> = HashMap::new();
    let mut global: HashMap<String, String> = HashMap::new();
    let mut master: HashMap<String, String> = HashMap::new();
    let mut group: HashMap<String, String> = HashMap::new();
    let mut current: Option<HashMap<String, String>> = None;
    #[derive(PartialEq, Clone, Copy)]
    enum Header {
        Control,
        Global,
        Master,
        Group,
        Region,
        Other,
    }
    let mut header = Header::Other;
    let mut group_index: u32 = 0;
    let mut regions: Vec<SfzRegion> = Vec::new();

    macro_rules! flush_region {
        () => {
            if header == Header::Region {
                if let Some(cur) = &current {
                    let merged = merge(&[&control, &global, &master, &group, cur]);
                    if let Some(r) = build_region(&merged, &base_dir, group_index) {
                        regions.push(r);
                    }
                }
            }
        };
    }

    for t in tokenize(text) {
        match t {
            Tok::Header(name) => {
                flush_region!();
                header = match name.as_str() {
                    "control" => Header::Control,
                    "global" => Header::Global,
                    "master" => Header::Master,
                    "group" => Header::Group,
                    "region" => Header::Region,
                    _ => Header::Other,
                };
                let fresh = HashMap::new();
                current = Some(fresh);
                match header {
                    Header::Control => {}
                    Header::Global => {
                        master = HashMap::new();
                        group = HashMap::new();
                    }
                    Header::Master => {
                        group = HashMap::new();
                    }
                    Header::Group => {
                        group_index += 1;
                    }
                    _ => {}
                }
            }
            Tok::Op(key, value) => {
                if let Some(cur) = &mut current {
                    cur.insert(key, value);
                }
            }
        }
        // `control`/`global`/`master`/`group` each accumulate opcodes into
        // their own scope (only `region`'s own `current` actually gets
        // read from directly) — resynced here after every token rather
        // than only on a header change, since a header's own opcodes
        // arrive as `Op` tokens one at a time right after it.
        match header {
            Header::Control => control = current.clone().unwrap_or_default(),
            Header::Global => global = current.clone().unwrap_or_default(),
            Header::Master => master = current.clone().unwrap_or_default(),
            Header::Group => group = current.clone().unwrap_or_default(),
            _ => {}
        }
    }
    flush_region!();

    // Labeled CCs (label_ccN) become macros; set_ccN gives their default.
    let mut controls: Vec<SfzControl> = Vec::new();
    for (k, v) in control.iter() {
        if let Some(rest) = k.strip_prefix("label_cc") {
            if let Ok(cc) = rest.parse::<u32>() {
                let default = control.get(&format!("set_cc{cc}")).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                controls.push(SfzControl { cc, label: v.clone(), value: (default / 127.0).clamp(0.0, 1.0) });
            }
        }
    }
    controls.sort_by_key(|c| c.cc);

    let keyswitches = collect_keyswitches(&regions);
    SfzInstrument { path: path.to_string(), name: preset_name_from_path(path), regions, controls, keyswitches }
}

/// The switch-key range/default/labels, from whichever regions declare
/// them.
fn collect_keyswitches(regions: &[SfzRegion]) -> Option<SfzKeyswitches> {
    let mut ks: Option<SfzKeyswitches> = None;
    for r in regions {
        let o = &r.opcodes;
        let (Some(lo_raw), Some(hi_raw)) = (o.get("sw_lokey"), o.get("sw_hikey")) else { continue };
        let (Some(lo), Some(hi)) = (parse_sfz_key(lo_raw), parse_sfz_key(hi_raw)) else { continue };
        let entry = ks.get_or_insert_with(|| SfzKeyswitches {
            lo,
            hi,
            initial: o.get("sw_default").and_then(|v| parse_sfz_key(v)).unwrap_or(lo),
            labels: HashMap::new(),
        });
        entry.lo = entry.lo.min(lo);
        entry.hi = entry.hi.max(hi);
        if let (Some(sw_last), Some(label)) = (r.sw_last, o.get("sw_label")) {
            entry.labels.entry(sw_last).or_insert_with(|| label.clone());
        }
    }
    ks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_note_names_matching_allodiums_c5_convention() {
        assert_eq!(parse_sfz_key("c4"), Some(60));
        assert_eq!(parse_sfz_key("c#4"), Some(61));
        assert_eq!(parse_sfz_key("db4"), Some(61));
        assert_eq!(parse_sfz_key("C-1"), Some(0));
        assert_eq!(parse_sfz_key("60"), Some(60));
    }

    #[test]
    fn resolve_path_joins_and_normalizes() {
        assert_eq!(resolve_path("instruments/Bass", "../../samples/basses/x.ogg"), Some("samples/basses/x.ogg".to_string()));
        assert_eq!(resolve_path("", ".."), None);
    }

    #[test]
    fn parses_a_simple_region_with_global_envelope() {
        let sfz = r#"
<control>
label_cc1=Cutoff
set_cc1=64
<global>
ampeg_attack=0.001 ampeg_decay=0.3 ampeg_sustain=60 ampeg_release=0.05
<region> sample=kick.wav pitch_keycenter=36
"#;
        let inst = parse_sfz(sfz, "instruments/Drums/Kit.sfz");
        assert_eq!(inst.regions.len(), 1);
        let r = &inst.regions[0];
        assert_eq!(r.sample, "instruments/Drums/kick.wav");
        assert_eq!(r.keycenter, 36);
        assert_eq!(r.opcodes.get("ampeg_attack").map(String::as_str), Some("0.001"));
        assert_eq!(inst.controls.len(), 1);
        assert_eq!(inst.controls[0].cc, 1);
        assert!((inst.controls[0].value - 64.0 / 127.0).abs() < 1e-9);
    }

    #[test]
    fn a_looping_sustain_region_carries_explicit_loop_points() {
        let sfz = "<region> sample=pad.wav loop_mode=loop_sustain loop_start=100 loop_end=5000";
        let inst = parse_sfz(sfz, "instruments/Pads/Warm.sfz");
        match &inst.regions[0].loop_ {
            Some(SfzLoop::Explicit { start, end }) => {
                assert_eq!(*start, 100.0);
                assert_eq!(*end, 5000.0);
            }
            other => panic!("expected an explicit loop, got {other:?}"),
        }
    }

    #[test]
    fn a_region_outside_the_sfz_default_trigger_is_skipped() {
        let sfz = "<region> sample=rel.wav trigger=release";
        let inst = parse_sfz(sfz, "instruments/X/Y.sfz");
        assert!(inst.regions.is_empty());
    }

    #[test]
    fn define_substitution_applies_before_tokenizing() {
        let sfz = "#define $ROOT 36\n<region> sample=a.wav key=$ROOT";
        let inst = parse_sfz(sfz, "instruments/X/Y.sfz");
        assert_eq!(inst.regions[0].lokey, 36);
    }
}
