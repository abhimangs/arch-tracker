//! The animated pictures Clawd can play: all of clawd-pet's (MIT, unchanged, in assets/clawd),
//! one chosen per state in the settings. Built into the program.

#[derive(rust_embed::Embed)]
#[folder = "assets/clawd/"]
struct Files;

/// What each picture is called: its file name without "clawd-" and ".svg", sorted.
pub fn names() -> Vec<String> {
    let mut v: Vec<String> = Files::iter()
        .filter_map(|f| {
            let n = f.strip_prefix("clawd-")?.strip_suffix(".svg")?;
            valid(n).then(|| n.to_string())
        })
        .collect();
    v.sort();
    v
}

pub fn exists(name: &str) -> bool {
    valid(name) && Files::get(&format!("clawd-{name}.svg")).is_some()
}

/// The picture's SVG.
pub fn svg(name: &str) -> Option<String> {
    if !valid(name) {
        return None;
    }
    let f = Files::get(&format!("clawd-{name}.svg"))?;
    String::from_utf8(f.data.into_owned()).ok()
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_picture_is_there_and_plays() {
        let names = names();
        assert_eq!(names.len(), 148);
        for n in &names {
            let d = super::super::anim::Doc::parse(&svg(n).unwrap())
                .unwrap_or_else(|e| panic!("{n}: {e:#}"));
            assert!(d.animated() || n == "static-base", "{n} doesn't move");
        }
        for n in [
            "working-building",
            "working-beacon",
            "celebrating",
            "sleeping",
            "429",
        ] {
            assert!(exists(n), "{n}");
        }
        assert!(!exists("../etc/passwd") && !exists("Sleeping") && !exists(""));
        assert_eq!(svg("nope"), None);
    }
}
