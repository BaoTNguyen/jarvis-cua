//! Canonical one-command-per-line grammar shared by the brain and executors.

use serde::{Deserialize, Serialize};

pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_WAIT_MS: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Command {
    Move { x: i64, y: i64 },
    Click { x: i64, y: i64, button: Button, count: u32 },
    Double { x: i64, y: i64 },
    Drag { x1: i64, y1: i64, x2: i64, y2: i64 },
    Stroke { points: Vec<(i64, i64)> },
    WatchRegion { x1: i64, y1: i64, x2: i64, y2: i64, key: String, duration_ms: u64 },
    Scroll { x: i64, y: i64, dx: i64, dy: i64 },
    Type { text: String },
    Press { keys: Vec<String> },
    Hold { key: String },
    Release { key: String },
    Wait { ms: u64 },
    Open { target: String },
    FocusWindow { query: String },
    Read { filter: String, max_lines: usize },
    Zoom { x1: i64, y1: i64, x2: i64, y2: i64 },
    PressElement { n: u32 },
    TypeElement { n: u32, text: String },
    FocusElement { n: u32 },
    ClickRef { ref_id: String },
    TypeRef { ref_id: String, text: String },
    ClickTarget { description: String, button: Button },
    Say { text: String },
    Done { summary: String },
    NoInput { verb: String, raw: String },
}

impl Command {
    pub fn is_element(&self) -> bool {
        matches!(
            self,
            Command::PressElement { .. }
                | Command::TypeElement { .. }
                | Command::FocusElement { .. }
                | Command::ClickRef { .. }
                | Command::TypeRef { .. }
                | Command::ClickTarget { .. }
        )
    }

    pub fn posts_input(&self) -> bool {
        !matches!(
            self,
            Command::Say { .. }
                | Command::Done { .. }
                | Command::NoInput { .. }
                | Command::Wait { .. }
                | Command::Read { .. }
                | Command::Zoom { .. }
        )
    }

    pub fn is_mutating(&self) -> bool {
        matches!(
            self,
            Command::Click { .. }
                | Command::Double { .. }
                | Command::Drag { .. }
                | Command::Stroke { .. }
                | Command::WatchRegion { .. }
                | Command::Type { .. }
                | Command::Press { .. }
                | Command::PressElement { .. }
                | Command::TypeElement { .. }
                | Command::ClickRef { .. }
                | Command::TypeRef { .. }
                | Command::ClickTarget { .. }
        )
    }
}

fn parse_int(tok: Option<&str>) -> Result<i64, String> {
    let raw = tok.ok_or_else(|| "missing number".to_string())?;
    let trimmed = raw
        .trim_end_matches(',')
        .split_once('=')
        .map(|(_, v)| v)
        .unwrap_or(raw);
    trimmed
        .parse::<i64>()
        .or_else(|_| trimmed.parse::<f64>().map(|f| f.round() as i64))
        .map_err(|_| "not a number".to_string())
}

fn next_num<'a>(toks: &mut impl Iterator<Item = &'a str>) -> Result<i64, String> {
    for t in toks.by_ref() {
        let low = t.to_ascii_lowercase();
        if matches!(low.as_str(), "x" | "y" | "x1" | "y1" | "x2" | "y2" | "dx" | "dy") {
            continue;
        }
        return parse_int(Some(t));
    }
    Err("missing number".into())
}

fn parse_element_id(tok: &str) -> Option<Result<u32, String>> {
    let digits = tok.strip_prefix('#')?;
    Some(match digits.parse::<u32>() {
        Ok(n) if (1..=100_000).contains(&n) => Ok(n),
        _ => Err("bad element id".into()),
    })
}

pub fn unquote(s: &str) -> Result<(String, &str), String> {
    let s = s.trim_start();
    let mut chars = s.char_indices();
    if !matches!(chars.next(), Some((_, '"'))) {
        return Err("expected a quoted string".into());
    }
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Ok((out, &s[i + 1..])),
            '\\' => match chars.next() {
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                Some((_, c @ ('"' | '\\'))) => out.push(c),
                _ => return Err("bad escape".into()),
            },
            c => out.push(c),
        }
    }
    Err("unterminated string".into())
}

pub fn parse_line(line: &str) -> Result<Command, String> {
    let line = line.trim();
    if line.is_empty() {
        return Err("empty line".into());
    }
    let (verb, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    let coord_norm = rest.replace([',', '(', ')', '[', ']'], " ");
    let mut coord_toks = coord_norm.split_whitespace();
    let mut toks = rest.split_whitespace();

    let cmd = match verb {
        "move" => {
            let cmd = Command::Move {
                x: next_num(&mut coord_toks)?,
                y: next_num(&mut coord_toks)?,
            };
            if coord_toks.next().is_some() {
                return Err("too many arguments".into());
            }
            return Ok(cmd);
        }
        "click" => {
            if rest.starts_with('"') {
                let (description, tail) = unquote(rest)?;
                let button = match tail.trim().to_ascii_lowercase().as_str() {
                    "right" => Button::Right,
                    "middle" => Button::Middle,
                    _ => Button::Left,
                };
                return Ok(Command::ClickTarget { description, button });
            }
            if let Some(first) = rest.split_whitespace().next()
                && first.starts_with('@')
            {
                crate::refs::parse_qualified_ref(first)?;
                return Ok(Command::ClickRef {
                    ref_id: first.to_string(),
                });
            }
            if let Some(n) = toks.clone().next().and_then(parse_element_id) {
                return Ok(Command::PressElement { n: n? });
            }
            let (x, y) = (next_num(&mut coord_toks)?, next_num(&mut coord_toks)?);
            let mut button = Button::Left;
            let mut count = 1;
            for t in coord_toks.by_ref() {
                match t {
                    "left" => button = Button::Left,
                    "right" => button = Button::Right,
                    "middle" => button = Button::Middle,
                    t if t.starts_with('x') => {
                        count = t[1..].parse::<u32>().map_err(|_| "bad click count")?;
                        if !(1..=3).contains(&count) {
                            return Err("click count must be 1 to 3".into());
                        }
                    }
                    _ => return Err(format!("unknown click option {t}")),
                }
            }
            return Ok(Command::Click { x, y, button, count });
        }
        "double" => {
            let cmd = Command::Double {
                x: next_num(&mut coord_toks)?,
                y: next_num(&mut coord_toks)?,
            };
            if coord_toks.next().is_some() {
                return Err("too many arguments".into());
            }
            return Ok(cmd);
        }
        "zoom" => {
            let cmd = Command::Zoom {
                x1: next_num(&mut coord_toks)?,
                y1: next_num(&mut coord_toks)?,
                x2: next_num(&mut coord_toks)?,
                y2: next_num(&mut coord_toks)?,
            };
            if coord_toks.next().is_some() {
                return Err("too many arguments".into());
            }
            return Ok(cmd);
        }
        "drag" => {
            let cmd = Command::Drag {
                x1: next_num(&mut coord_toks)?,
                y1: next_num(&mut coord_toks)?,
                x2: next_num(&mut coord_toks)?,
                y2: next_num(&mut coord_toks)?,
            };
            if coord_toks.next().is_some() {
                return Err("too many arguments".into());
            }
            return Ok(cmd);
        }
        "stroke" | "path" | "curve" => {
            let mut nums = Vec::new();
            for t in coord_toks.by_ref() {
                let low = t.to_ascii_lowercase();
                if matches!(low.as_str(), "x" | "y" | "x1" | "y1" | "x2" | "y2") {
                    continue;
                }
                nums.push(parse_int(Some(t))?);
                if nums.len() >= 128 {
                    break;
                }
            }
            if nums.len() < 4 || nums.len() % 2 != 0 {
                return Err("stroke requires at least 2 (x, y) coordinate pairs".into());
            }
            let points = nums.chunks_exact(2).map(|c| (c[0], c[1])).collect();
            return Ok(Command::Stroke { points });
        }
        "watch" => {
            let x1 = next_num(&mut coord_toks)?;
            let y1 = next_num(&mut coord_toks)?;
            let x2 = next_num(&mut coord_toks)?;
            let y2 = next_num(&mut coord_toks)?;
            let key_tok = coord_toks
                .next()
                .ok_or_else(|| "watch requires a key name".to_string())?;
            let key = key_tok.trim_matches('"').to_string();
            let duration_ms = coord_toks
                .next()
                .and_then(|t| t.parse::<u64>().ok())
                .unwrap_or(5_000)
                .clamp(200, 15_000);
            return Ok(Command::WatchRegion {
                x1,
                y1,
                x2,
                y2,
                key,
                duration_ms,
            });
        }
        "scroll" => {
            let cmd = Command::Scroll {
                x: next_num(&mut coord_toks)?,
                y: next_num(&mut coord_toks)?,
                dx: next_num(&mut coord_toks)?,
                dy: next_num(&mut coord_toks)?,
            };
            if coord_toks.next().is_some() {
                return Err("too many arguments".into());
            }
            return Ok(cmd);
        }
        "type" => {
            if let Some(first) = rest.split_whitespace().next()
                && first.starts_with('@')
            {
                crate::refs::parse_qualified_ref(first)?;
                let (text, tail) = unquote(&rest[first.len()..])?;
                if !tail.trim().is_empty() {
                    return Err("text after closing quote".into());
                }
                return check_len(Command::TypeRef {
                    ref_id: first.to_string(),
                    text,
                });
            }
            if let Some(first) = rest.split_whitespace().next()
                && let Some(n) = parse_element_id(first)
            {
                let (text, tail) = unquote(&rest[first.len()..])?;
                if !tail.trim().is_empty() {
                    return Err("text after closing quote".into());
                }
                return check_len(Command::TypeElement { n: n?, text });
            }
            let (text, tail) = unquote(rest)?;
            if !tail.trim().is_empty() {
                return Err("text after closing quote".into());
            }
            return check_len(Command::Type { text });
        }
        "press" => {
            let combo = toks.next().ok_or("missing key")?.trim_matches('"');
            if combo.starts_with('@') {
                crate::refs::parse_qualified_ref(combo)?;
                return Ok(Command::ClickRef {
                    ref_id: combo.to_string(),
                });
            }
            if let Some(n) = parse_element_id(combo) {
                return Ok(Command::PressElement { n: n? });
            }
            let keys: Vec<String> = combo.split('+').map(|k| k.to_ascii_lowercase()).collect();
            if keys.iter().any(String::is_empty) {
                return Err("empty key in combo".into());
            }
            Command::Press { keys }
        }
        "focus" => {
            if let Some(first) = rest.split_whitespace().next()
                && let Some(n) = parse_element_id(first)
            {
                return Ok(Command::FocusElement { n: n? });
            }
            let query = unquote(rest)
                .map(|(t, _)| t)
                .unwrap_or_else(|_| rest.to_string())
                .trim()
                .to_string();
            if query.is_empty() {
                return Err("focus needs #N or a window title".into());
            }
            return Ok(Command::FocusWindow { query });
        }
        "hold" => Command::Hold {
            key: toks.next().ok_or("missing key")?.to_ascii_lowercase(),
        },
        "release" => Command::Release {
            key: toks.next().ok_or("missing key")?.to_ascii_lowercase(),
        },
        "wait" => {
            let ms = parse_int(toks.next())?;
            if !(0..=MAX_WAIT_MS as i64).contains(&ms) {
                return Err("wait out of range".into());
            }
            return Ok(Command::Wait { ms: ms as u64 });
        }
        "open" => {
            let target = unquote(rest)
                .map(|(t, _)| t)
                .unwrap_or_else(|_| rest.to_string())
                .trim()
                .to_string();
            if target.is_empty() {
                return Err("open needs a URL or app name".into());
            }
            return Ok(Command::Open { target });
        }
        "read" => {
            let (filter, tail) = if rest.starts_with('"') {
                let (f, rem) = unquote(rest)?;
                (f, rem.to_string())
            } else {
                let mut parts = rest.split_whitespace();
                let first = parts.next().unwrap_or("").to_string();
                let rem = parts.collect::<Vec<_>>().join(" ");
                (first, rem)
            };
            let max_lines = tail
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(40)
                .clamp(1, 200);
            return Ok(Command::Read { filter, max_lines });
        }
        "say" => {
            let text = unquote(rest).map(|(t, _)| t).unwrap_or_else(|_| rest.to_string());
            return Ok(Command::Say { text });
        }
        "done" => {
            let summary = unquote(rest).map(|(t, _)| t).unwrap_or_else(|_| rest.to_string());
            return Ok(Command::Done { summary });
        }
        "inspect" | "note" | "task" | "point" => {
            return Ok(Command::NoInput {
                verb: verb.to_string(),
                raw: rest.to_string(),
            });
        }
        other => return Err(format!("unknown verb {other}")),
    };

    if toks.next().is_some() {
        return Err("too many arguments".into());
    }
    Ok(cmd)
}

fn check_len(cmd: Command) -> Result<Command, String> {
    match &cmd {
        Command::Type { text } | Command::TypeElement { text, .. }
            if text.chars().count() > MAX_TYPE_CHARS =>
        {
            Err("text too long".into())
        }
        _ => Ok(cmd),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_core_commands() {
        assert_eq!(parse_line("move 120 340").unwrap(), Command::Move { x: 120, y: 340 });
        assert_eq!(
            parse_line("click 640 360 right x2").unwrap(),
            Command::Click { x: 640, y: 360, button: Button::Right, count: 2 }
        );
        assert_eq!(
            parse_line(r#"type #2 "hello\nworld""#).unwrap(),
            Command::TypeElement { n: 2, text: "hello\nworld".into() }
        );
        assert_eq!(
            parse_line("press ctrl+shift+t").unwrap(),
            Command::Press { keys: vec!["ctrl".into(), "shift".into(), "t".into()] }
        );
        assert_eq!(
            parse_line("click X Y 625 300 left").unwrap(),
            Command::Click { x: 625, y: 300, button: Button::Left, count: 1 }
        );
        assert_eq!(
            parse_line("click 471,364 left").unwrap(),
            Command::Click { x: 471, y: 364, button: Button::Left, count: 1 }
        );
        assert_eq!(
            parse_line("click (471, 364) left").unwrap(),
            Command::Click { x: 471, y: 364, button: Button::Left, count: 1 }
        );
        assert_eq!(parse_line(r#"say "Ready""#).unwrap(), Command::Say { text: "Ready".into() });
        assert!(parse_line("rm -rf /").is_err());
    }
}
