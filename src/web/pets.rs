//! Codex pets in the dashboard: the ones installed in ~/.codex/pets (their sheets served for the
//! previews), and the community gallery at petdex.dev, which the tracker reaches only when you
//! search it (its list, at most once a day) or install a pet from it (that pet's two files).

use super::{Ctx, JsonBody, Params, VIEWER_MSG, err};
use crate::overlay::pets;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path as FsPath, PathBuf};

const GALLERY: &str = "https://petdex.dev/api/manifest";
/// Pets come from the gallery's own file host, nowhere else.
const ASSETS: &str = "https://assets.petdex.dev/";
const LIST_TTL_SECS: u64 = 86_400;

fn cache_file() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::util::home().join(".cache"))
        .join("arch-tracker/petdex.json")
}

/// Downloads a file over HTTPS with curl (no larger than \`max\` bytes).
async fn fetch(url: &str, to: &FsPath, max: u64) -> anyhow::Result<()> {
    let ok = tokio::process::Command::new("curl")
        .args([
            "-fsSL",
            // Brackets and braces in a URL are characters, not curl's patterns.
            "--globoff",
            "--proto",
            "=https",
            "--max-time",
            "60",
            "--max-filesize",
        ])
        .arg(max.to_string())
        .arg("-o")
        .arg(to)
        .arg(url)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await?
        .success();
    anyhow::ensure!(ok, "the download failed");
    Ok(())
}

/// A pet of the gallery's list, as much of it as is used here (it has thousands).
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Offered {
    #[serde(deserialize_with = "text")]
    slug: Option<String>,
    #[serde(deserialize_with = "text")]
    display_name: Option<String>,
    #[serde(deserialize_with = "text")]
    kind: Option<String>,
    #[serde(deserialize_with = "text")]
    spritesheet_url: Option<String>,
    #[serde(deserialize_with = "text")]
    pet_json_url: Option<String>,
}

#[derive(Deserialize)]
struct Offer {
    pets: Option<Vec<Entry>>,
}

/// Read each on its own: one that isn't a pet at all is an empty one.
struct Entry(Offered);

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        Ok(Entry(serde_json::from_value(v).unwrap_or_default()))
    }
}

/// A text; anything else there is none (one odd pet must not hide all the others).
fn text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) => Some(s),
        _ => None,
    })
}

/// The gallery's list, from the copy kept for a day.
async fn gallery() -> anyhow::Result<Vec<Offered>> {
    // Two at once would download into the same file.
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let file = cache_file();
    let fresh = std::fs::metadata(&file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs() < LIST_TTL_SECS);
    if !fresh {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = file.with_extension("part");
        fetch(GALLERY, &tmp, 32 << 20).await?;
        // Only a list is kept: a page served in its place (maintenance, a captcha) would
        // otherwise stand in for the gallery for a whole day.
        if let Err(e) = read_offer(&tmp).await {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        std::fs::rename(&tmp, &file)?;
    }
    read_offer(&file).await
}

async fn read_offer(file: &std::path::Path) -> anyhow::Result<Vec<Offered>> {
    let f = std::fs::File::open(file)?;
    let read = move || serde_json::from_reader::<_, Offer>(std::io::BufReader::new(f));
    let pets = tokio::task::spawn_blocking(read).await??.pets;
    Ok((pets.into_iter().flatten()).map(|e| e.0).collect())
}

/// A gallery entry as the dashboard shows it, when its files come from the gallery's host.
fn entry(p: &Offered) -> Option<Value> {
    let slug = p.slug.as_deref()?;
    let sprite = p.spritesheet_url.as_deref()?;
    if !pets::valid_name(slug) || !sprite.starts_with(ASSETS) {
        return None;
    }
    Some(json!({
        "slug": slug,
        "name": p.display_name.as_deref().unwrap_or(slug).chars().take(60).collect::<String>(),
        "kind": p.kind.as_deref().unwrap_or(""),
        "sprite": sprite,
    }))
}

/// The pets installed, and the one Codex sessions show.
pub async fn installed(State(ctx): State<Ctx>) -> Response {
    let chosen = ctx.web.config().overlay.codex_pet;
    let list = tokio::task::spawn_blocking(pets::installed)
        .await
        .unwrap_or_default();
    let pets: Vec<Value> = list
        .into_iter()
        .map(|(name, shown)| json!({"name": name, "shown": shown}))
        .collect();
    Json(json!({"pets": pets, "chosen": chosen})).into_response()
}

/// An installed pet's sprite sheet, for its preview.
pub async fn sheet(Path(name): Path<String>) -> Response {
    let Some(path) = pets::sheet_path(&name) else {
        return err(StatusCode::NOT_FOUND, "not found");
    };
    let kind = if path.extension().is_some_and(|x| x == "png") {
        "image/png"
    } else {
        "image/webp"
    };
    // In pieces: a page shows dozens of these at once, some of them megabytes.
    let pieces = |f| {
        futures_util::stream::try_unfold(f, |mut f: tokio::fs::File| async move {
            use tokio::io::AsyncReadExt;
            let mut b = vec![0u8; 64 << 10];
            let n = f.read(&mut b).await?;
            b.truncate(n);
            Ok::<_, std::io::Error>((n > 0).then_some((b, f)))
        })
    };
    match tokio::fs::File::open(&path).await {
        Ok(f) => (
            [
                (header::CONTENT_TYPE, kind),
                (header::CACHE_CONTROL, "private, max-age=300"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            ],
            axum::body::Body::from_stream(pieces(f)),
        )
            .into_response(),
        Err(_) => err(StatusCode::NOT_FOUND, "not found"),
    }
}

#[derive(Deserialize)]
pub struct GalleryQ {
    #[serde(default)]
    q: String,
}

/// The gallery, searched by name or kind (at most 48 pets).
pub async fn search(State(ctx): State<Ctx>, Params(q): Params<GalleryQ>) -> Response {
    if ctx.web.viewer {
        return err(StatusCode::FORBIDDEN, VIEWER_MSG);
    }
    let all = match gallery().await {
        Ok(v) => v,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("The pet gallery (petdex.dev) couldn't be reached: {e:#}."),
            );
        }
    };
    let q = q.q.trim().to_lowercase();
    // Best first: the name itself, then a word of it starting so, then the name or kind holding it.
    let rank = |p: &Offered| -> Option<u8> {
        if q.is_empty() {
            return Some(0);
        }
        let name = p.display_name.as_deref().unwrap_or("").to_lowercase();
        let slug = p.slug.as_deref().unwrap_or("");
        let kind = p.kind.as_deref().unwrap_or("").to_lowercase();
        if name == q || slug == q {
            Some(0)
        } else if name
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w.starts_with(&q))
            || slug.split('-').any(|w| w.starts_with(&q))
        {
            Some(1)
        } else if name.contains(&q) || slug.contains(&q) || kind.contains(&q) {
            Some(2)
        } else {
            None
        }
    };
    let mut ranked: Vec<(u8, &Offered)> = all.iter().filter_map(|p| Some((rank(p)?, p))).collect();
    ranked.sort_by_key(|(r, _)| *r);
    let hits: Vec<Value> = ranked
        .into_iter()
        .filter_map(|(_, p)| entry(p))
        .take(48)
        .collect();
    Json(json!({"total": all.len(), "pets": hits})).into_response()
}

#[derive(Deserialize)]
pub struct InstallBody {
    slug: String,
}

/// Installs a gallery pet into ~/.codex/pets (Codex's app sees it there too).
pub async fn install(State(ctx): State<Ctx>, JsonBody(b): JsonBody<InstallBody>) -> Response {
    if ctx.web.viewer {
        return err(StatusCode::FORBIDDEN, VIEWER_MSG);
    }
    if !pets::valid_name(&b.slug) {
        return err(StatusCode::BAD_REQUEST, "No pet by that name.");
    }
    let all = match gallery().await {
        Ok(v) => v,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("The pet gallery couldn't be reached: {e:#}."),
            );
        }
    };
    let Some(p) = all
        .iter()
        .find(|p| p.slug.as_deref() == Some(b.slug.as_str()))
    else {
        return err(StatusCode::NOT_FOUND, "No pet by that name in the gallery.");
    };
    let (Some(sprite), Some(meta)) = (p.spritesheet_url.as_deref(), p.pet_json_url.as_deref())
    else {
        return err(
            StatusCode::BAD_GATEWAY,
            "The gallery has no files for that pet.",
        );
    };
    if !sprite.starts_with(ASSETS) || !meta.starts_with(ASSETS) {
        return err(
            StatusCode::BAD_GATEWAY,
            "That pet's files aren't on the gallery's host.",
        );
    }
    match put(
        &b.slug,
        sprite,
        meta,
        p.display_name.as_deref().unwrap_or(&b.slug),
    )
    .await
    {
        Ok(()) => Json(json!({"ok": true, "name": b.slug})).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, format!("Not installed: {e:#}.")),
    }
}

async fn put(slug: &str, sprite: &str, meta: &str, shown: &str) -> anyhow::Result<()> {
    let dir = pets::dir();
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".arch-tracker-{slug}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir(&tmp)?;
    let done = async {
        fetch(sprite, &tmp.join("sheet.part"), 16 << 20).await?;
        fetch(meta, &tmp.join("theirs.json"), 64 << 10).await?;
        let bytes = std::fs::read(tmp.join("sheet.part"))?;
        // The gallery serves some sheets as PNG under a .webp name: kept as what they are.
        let kind = pets::kind_of(&bytes);
        let ok = pets::dimensions(&bytes)
            .and_then(|(w, h)| pets::layout(w, h))
            .is_some();
        let (Some(kind), true) = (kind, ok) else {
            anyhow::bail!("its file isn't a pet's sprite sheet");
        };
        let file = format!("spritesheet.{kind}");
        std::fs::rename(tmp.join("sheet.part"), tmp.join(&file))?;
        // Our own short pet.json: the name it goes by, a line about it, its sheet.
        let theirs: Value = std::fs::read_to_string(tmp.join("theirs.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let about: String = theirs["description"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(300)
            .collect();
        let manifest = json!({
            "id": slug,
            "displayName": shown.chars().take(60).collect::<String>(),
            "description": about,
            "spritesheetPath": file,
        });
        std::fs::write(tmp.join("pet.json"), serde_json::to_vec_pretty(&manifest)?)?;
        std::fs::remove_file(tmp.join("theirs.json"))?;
        let to = dir.join(slug);
        let _ = std::fs::remove_dir_all(&to);
        std::fs::rename(&tmp, &to)?;
        anyhow::Ok(())
    }
    .await;
    if done.is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Installs a gallery pet whose sheet is a PNG served under a .webp name (network; run
    /// alone: it points CODEX_HOME at a scratch folder).
    #[test]
    fn one_odd_pet_of_the_gallery_hides_no_other() {
        let odd =
            r#"{"pets":[null,"x",{"slug":1,"kind":["x"]},{"slug":"cat","displayName":"Cat"}]}"#;
        let o: super::Offer = serde_json::from_str(odd).unwrap();
        let slugs: Vec<_> = (o.pets.unwrap().into_iter()).map(|p| p.0.slug).collect();
        assert_eq!(slugs, [None, None, None, Some("cat".to_string())]);
        let none: super::Offer = serde_json::from_str(r#"{"pets":null}"#).unwrap();
        assert!(none.pets.is_none());
    }

    #[tokio::test]
    #[ignore]
    async fn installs_a_png_pet_from_the_gallery() {
        let home = std::env::temp_dir().join(format!("at-petput-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        // SAFETY: this test runs alone (ignored by default), nothing else reads the variable.
        unsafe { std::env::set_var("CODEX_HOME", &home) };
        put(
            "dragon-default",
            "https://assets.petdex.dev/pets/dragon-default-2c978b0fed67/sprite.png",
            "https://assets.petdex.dev/pets/dragon-default-2c978b0fed67/petjson.json",
            "dragon",
        )
        .await
        .unwrap();
        let sheet = pets::sheet_path("dragon-default").unwrap();
        assert!(sheet.ends_with("spritesheet.png"));
        assert!(pets::Pet::load("dragon-default", &[64]).is_ok());
        std::fs::remove_dir_all(&home).ok();
    }
}
