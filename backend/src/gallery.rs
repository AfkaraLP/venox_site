//! Art gallery mirrored from Venox's Discord art channel.
//!
//! A bot token reads the channel over the REST API (no gateway needed), the
//! images Venox posts are downloaded once (Discord CDN links expire) and get a
//! thumbnail plus an edge fingerprint. Near-duplicates (the same piece with
//! different lighting / post effects / colours, posted in one message or a
//! few minutes apart) are grouped when the gallery is served, so changing the
//! thresholds below regroups everything without a resync.

use anyhow::{Context, Result, bail};
use image::{DynamicImage, GenericImageView, ImageFormat};
use reqwest::Client;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

pub const ART_CHANNEL_ID: &str = "1521900091529756702";
pub const VENOX_USER_ID: &str = "292596198119047168";

/// Min similarity of two edge fingerprints to count as the same piece.
/// On Venox's whole channel (2026-12-10) variants (post effects, vignette,
/// recolour, square crop of a wide piece, reframed sketch sheet) score >= 0.80
/// and different pieces <= 0.67 (different lone figures on white).
const SAME_PIECE_MIN_SIMILARITY: f64 = 0.75;
/// Variants posted in separate messages must be at most this far apart.
const SAME_PIECE_WINDOW_MS: u64 = 6 * 60 * 60 * 1000;
/// Messages whose images are all one piece even though the matcher can't
/// tell: recompositions with a different crop, zoom and text layout.
/// "did you say potential" (square icon + wide banner).
const ONE_PIECE_MESSAGES: &[&str] = &["1548418951023829155"];

const THUMB_MAX_EDGE: u32 = 720;
const LARGE_MAX_EDGE: u32 = 2048;
const SYNC_INTERVAL: Duration = Duration::from_secs(10 * 60);
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

// ---------------------------------------------------------------- Discord API

#[derive(Deserialize, Debug)]
struct Message {
    id: String,
    #[serde(rename = "type")]
    kind: u8,
    content: String,
    author: User,
    #[serde(default)]
    attachments: Vec<Attachment>,
    #[serde(default)]
    embeds: Vec<Embed>,
    #[serde(default)]
    mentions: Vec<User>,
}

#[derive(Deserialize, Debug)]
struct User {
    id: String,
    username: String,
    global_name: Option<String>,
}

#[derive(Deserialize, Debug)]
struct Attachment {
    id: String,
    filename: String,
    url: String,
    content_type: Option<String>,
}

#[derive(Deserialize, Debug)]
struct Embed {
    #[serde(rename = "type")]
    kind: Option<String>,
    url: Option<String>,
    thumbnail: Option<EmbedMedia>,
}

#[derive(Deserialize, Debug)]
struct EmbedMedia {
    url: String,
    proxy_url: Option<String>,
    content_type: Option<String>,
}

/// One image Venox posted, before it is downloaded.
struct Source {
    id: String,
    message_id: String,
    position: i64,
    filename: String,
    url: String,
    animated: bool,
}

async fn fetch_all_messages(client: &Client, token: &str) -> Result<Vec<Message>> {
    let mut all = Vec::new();
    let mut before: Option<String> = None;
    loop {
        let mut url = format!(
            "https://discord.com/api/v10/channels/{ART_CHANNEL_ID}/messages?limit=100"
        );
        if let Some(b) = &before {
            url.push_str("&before=");
            url.push_str(b);
        }
        let res = client
            .get(&url)
            .header("Authorization", format!("Bot {token}"))
            .send()
            .await?;
        if res.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let wait = res
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(5.0);
            tokio::time::sleep(Duration::from_secs_f64(wait + 0.5)).await;
            continue;
        }
        if !res.status().is_success() {
            bail!("discord {}: {}", res.status(), res.text().await.unwrap_or_default());
        }
        let page: Vec<Message> = serde_json::from_slice(&res.bytes().await?)?;
        let done = page.len() < 100;
        before = page.last().map(|m| m.id.clone());
        all.extend(page);
        if done || before.is_none() {
            break;
        }
    }
    Ok(all)
}

fn is_image(content_type: Option<&str>, name: &str) -> bool {
    match content_type {
        Some(ct) => ct.starts_with("image/"),
        None => {
            let n = name.to_ascii_lowercase();
            [".png", ".jpg", ".jpeg", ".gif", ".webp"]
                .iter()
                .any(|e| n.ends_with(e))
        }
    }
}

fn sources(msg: &Message) -> Vec<Source> {
    // 0 = normal message, 19 = reply; skip joins, pins, bot commands, ...
    if msg.author.id != VENOX_USER_ID || !(msg.kind == 0 || msg.kind == 19) {
        return vec![];
    }
    let mut out = Vec::new();
    for a in &msg.attachments {
        if !is_image(a.content_type.as_deref(), &a.filename) {
            continue; // videos, .kra files, ...
        }
        out.push(Source {
            id: a.id.clone(),
            message_id: msg.id.clone(),
            position: out.len() as i64,
            filename: a.filename.clone(),
            url: a.url.clone(),
            animated: a.content_type.as_deref() == Some("image/gif")
                || a.filename.to_ascii_lowercase().ends_with(".gif"),
        });
    }
    // Venox sometimes reposts his own art by pasting a CDN link
    for (i, e) in msg.embeds.iter().enumerate() {
        let (Some("image"), Some(t)) = (e.kind.as_deref(), &e.thumbnail) else {
            continue;
        };
        if !is_image(t.content_type.as_deref(), &t.url) {
            continue;
        }
        let original = e.url.clone().unwrap_or_else(|| t.url.clone());
        let filename = original
            .split('?')
            .next()
            .and_then(|p| p.rsplit('/').next())
            .unwrap_or("image")
            .to_string();
        out.push(Source {
            id: format!("{}-e{i}", msg.id),
            message_id: msg.id.clone(),
            position: out.len() as i64,
            animated: t.content_type.as_deref() == Some("image/gif"),
            filename,
            // proxy_url is freshly signed; the pasted link may have expired
            url: t.proxy_url.clone().unwrap_or(original),
        });
    }
    out
}

/// Plain-text caption from the Discord message (mentions resolved, markdown
/// markers dropped). Messages that are only a pasted image link get none.
fn caption(msg: &Message) -> String {
    let mut text = msg.content.clone();
    for u in &msg.mentions {
        let name = format!("@{}", u.global_name.as_deref().unwrap_or(&u.username));
        text = text
            .replace(&format!("<@{}>", u.id), &name)
            .replace(&format!("<@!{}>", u.id), &name);
    }
    let mut lines = Vec::new();
    for line in text.lines() {
        let line = line.trim_start_matches("-# ").trim();
        let words: Vec<&str> = line
            .split_whitespace()
            .filter(|w| !w.starts_with("http://") && !w.starts_with("https://"))
            .collect();
        let mut line = words.join(" ");
        for marker in ["**", "__", "~~", "||"] {
            line = line.replace(marker, "");
        }
        // channel / role mentions and custom emoji mean nothing off Discord
        line = strip_angle_tokens(&line);
        if !line.trim().is_empty() {
            lines.push(line.trim().to_string());
        }
    }
    lines.join("\n")
}

fn strip_angle_tokens(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        match tail.find('>') {
            Some(end) if tail[1..end].starts_with('#') => {
                out.push_str("another channel");
                rest = &tail[end + 1..];
            }
            Some(end)
                if tail[1..end].starts_with("@&")
                    || tail[1..end].starts_with(':')
                    || tail[1..end].starts_with("a:") =>
            {
                rest = &tail[end + 1..];
            }
            _ => {
                out.push('<');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn snowflake_ms(id: &str) -> u64 {
    let raw = id.split('-').next().unwrap_or(id);
    (raw.parse::<u64>().unwrap_or(0) >> 22) + DISCORD_EPOCH_MS
}

// ------------------------------------------------------------ image handling

/// Longest edge of the stored edge map.
const MAP_EDGE: u32 = 48;

/// Blurred edge-strength map of the image (aspect kept, longest edge 48),
/// scaled to 0..=255 and stored as `[w, h, pixels...]`.
/// Line art and shapes survive brightness, contrast, tint and vignette
/// changes, which is what Venox's "with / without post effects" variants
/// differ in, while plain backgrounds contribute nothing (dHash called two
/// different lone figures on white "the same").
pub fn fingerprint(img: &DynamicImage) -> Vec<u8> {
    let (iw, ih) = img.dimensions();
    let k = MAP_EDGE as f64 / iw.max(ih).max(1) as f64;
    let w = ((iw as f64 * k).round() as u32).clamp(8, MAP_EDGE);
    let h = ((ih as f64 * k).round() as u32).clamp(8, MAP_EDGE);
    let g = img
        .resize_exact(w + 2, h + 2, image::imageops::FilterType::Triangle)
        .to_luma8();
    // a little blur so a crop or reframe that shifts the art by a pixel or
    // two of the map still lines up
    let g = image::imageops::blur(&g, 0.8);
    let at = |x: u32, y: u32| f32::from(g.get_pixel(x, y)[0]);
    let mut mag = Vec::with_capacity((w * h) as usize);
    for y in 1..=h {
        for x in 1..=w {
            let gx = at(x + 1, y) - at(x - 1, y);
            let gy = at(x, y + 1) - at(x, y - 1);
            mag.push((gx * gx + gy * gy).sqrt());
        }
    }
    let max = mag.iter().cloned().fold(1.0f32, f32::max);
    let mut out = vec![w as u8, h as u8];
    out.extend(mag.iter().map(|v| (v / max * 255.0).round() as u8));
    out
}

struct EdgeMap {
    w: usize,
    h: usize,
    v: Vec<f32>,
}

impl EdgeMap {
    fn decode(b: &[u8]) -> Option<Self> {
        let (w, h) = (*b.first()? as usize, *b.get(1)? as usize);
        let v: Vec<f32> = b[2..].iter().map(|&x| f32::from(x)).collect();
        (w >= 8 && h >= 8 && v.len() == w * h).then_some(EdgeMap { w, h, v })
    }

    fn resized(&self, w: usize, h: usize) -> EdgeMap {
        let mut v = vec![0.0; w * h];
        let p = |x: usize, y: usize| self.v[y * self.w + x];
        for y in 0..h {
            for x in 0..w {
                let sx = ((x as f32 + 0.5) * self.w as f32 / w as f32 - 0.5).max(0.0);
                let sy = ((y as f32 + 0.5) * self.h as f32 / h as f32 - 0.5).max(0.0);
                let (x0, y0) = (sx as usize, sy as usize);
                let (x1, y1) = ((x0 + 1).min(self.w - 1), (y0 + 1).min(self.h - 1));
                let (fx, fy) = (sx - x0 as f32, sy - y0 as f32);
                v[y * w + x] = p(x0, y0) * (1.0 - fx) * (1.0 - fy)
                    + p(x1, y0) * fx * (1.0 - fy)
                    + p(x0, y1) * (1.0 - fx) * fy
                    + p(x1, y1) * fx * fy;
            }
        }
        EdgeMap { w, h, v }
    }
}

/// Pearson correlation of `t` against the window of `b` at (ox, oy).
fn ncc_at(t: &EdgeMap, b: &EdgeMap, ox: usize, oy: usize) -> f64 {
    let n = (t.w * t.h) as f64;
    let (mut sa, mut sb, mut sab, mut saa, mut sbb) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for y in 0..t.h {
        let row = &b.v[(y + oy) * b.w + ox..][..t.w];
        for (&p, &q) in t.v[y * t.w..][..t.w].iter().zip(row) {
            let (p, q) = (p as f64, q as f64);
            sa += p;
            sb += q;
            sab += p * q;
            saa += p * p;
            sbb += q * q;
        }
    }
    let c = sab - sa * sb / n;
    let va = saa - sa * sa / n;
    let vb = sbb - sb * sb / n;
    c / (va * vb).sqrt().max(1e-9)
}

/// Best correlation of `a` placed inside `b`, scaled to 60..100% of the
/// largest size that fits and slid over every position. Covers identical
/// framing (100%, no offset), slight reframes, and a crop of `b`.
fn best_inside(a: &EdgeMap, b: &EdgeMap) -> f64 {
    let fit = (b.w as f64 / a.w as f64).min(b.h as f64 / a.h as f64);
    let mut best = -1.0f64;
    for step in 0..=8 {
        let k = fit * (1.0 - step as f64 * 0.05);
        let (w, h) = ((a.w as f64 * k).round() as usize, (a.h as f64 * k).round() as usize);
        // a tiny template matches noise anywhere; demand real overlap
        if w < 8 || h < 8 || w > b.w || h > b.h || (w * h) as f64 * 2.2 < (b.w * b.h) as f64 {
            continue;
        }
        let t = a.resized(w, h);
        for oy in 0..=(b.h - h) {
            for ox in 0..=(b.w - w) {
                best = best.max(ncc_at(&t, b, ox, oy));
            }
        }
    }
    best
}

/// How alike two fingerprints are, -1..=1. Either may be a crop of the other.
pub fn similarity(a: &[u8], b: &[u8]) -> f64 {
    match (EdgeMap::decode(a), EdgeMap::decode(b)) {
        (Some(a), Some(b)) => best_inside(&a, &b).max(best_inside(&b, &a)),
        _ => -1.0,
    }
}

struct Processed {
    width: u32,
    height: u32,
    fingerprint: Vec<u8>,
    file: String,
    large: String,
    thumb: String,
}

/// JPEG rendition no larger than `max_edge`, transparency flattened onto white.
/// Transparency flattened onto white. Transparent PNGs store their empty
/// pixels as black, which would otherwise hide black line art entirely.
fn on_white(img: &DynamicImage) -> image::RgbImage {
    let rgba = img.to_rgba8();
    let mut rgb = image::RgbImage::new(rgba.width(), rgba.height());
    for (d, s) in rgb.pixels_mut().zip(rgba.pixels()) {
        let a = u16::from(s[3]);
        for c in 0..3 {
            d[c] = ((u16::from(s[c]) * a + 255 * (255 - a)) / 255) as u8;
        }
    }
    rgb
}

fn save_jpeg(img: &DynamicImage, max_edge: u32, quality: u8, path: &Path) -> Result<()> {
    let img = if img.width() > max_edge || img.height() > max_edge {
        img.resize(max_edge, max_edge, image::imageops::FilterType::Lanczos3)
    } else {
        img.clone()
    };
    let rgb = on_white(&img);
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    rgb.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality))?;
    Ok(())
}

fn process(bytes: &[u8], id: &str, dir: &Path) -> Result<Processed> {
    let format = image::guess_format(bytes).context("unknown image format")?;
    let ext = match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Gif => "gif",
        ImageFormat::WebP => "webp",
        other => bail!("unsupported image format {other:?}"),
    };
    let img = image::load_from_memory_with_format(bytes, format)?;
    let (width, height) = img.dimensions();
    let fingerprint = fingerprint(&DynamicImage::ImageRgb8(on_white(&img)));

    let file = format!("{id}.{ext}");
    std::fs::write(dir.join(&file), bytes)?;

    let thumb = format!("{id}.thumb.jpg");
    save_jpeg(&img.thumbnail(THUMB_MAX_EDGE, THUMB_MAX_EDGE), THUMB_MAX_EDGE, 85, &dir.join(&thumb))?;
    // GIFs stay the original so they keep animating in the lightbox
    let large = if format == ImageFormat::Gif {
        file.clone()
    } else {
        let name = format!("{id}.large.jpg");
        save_jpeg(&img, LARGE_MAX_EDGE, 90, &dir.join(&name))?;
        name
    };
    Ok(Processed {
        width,
        height,
        fingerprint,
        file,
        large,
        thumb,
    })
}

// ----------------------------------------------------------------- database

pub fn initialize_gallery_db(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS gallery_image (
            id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL,
            position INTEGER NOT NULL,
            caption TEXT NOT NULL,
            filename TEXT NOT NULL,
            width INTEGER NOT NULL,
            height INTEGER NOT NULL,
            animated INTEGER NOT NULL,
            file TEXT NOT NULL,
            large TEXT NOT NULL,
            thumb TEXT NOT NULL,
            fingerprint BLOB NOT NULL
        );",
    )?;
    Ok(())
}

#[derive(Serialize, Clone, Debug)]
pub struct GalleryImage {
    pub id: String,
    #[serde(skip)]
    pub message_id: String,
    pub posted_at: u64,
    pub caption: String,
    pub filename: String,
    pub width: u32,
    pub height: u32,
    pub animated: bool,
    /// the file exactly as posted
    pub original: String,
    /// at most 2048px, for viewing
    pub url: String,
    pub thumb: String,
    #[serde(skip)]
    pub fingerprint: Vec<u8>,
}

#[derive(Serialize, Debug)]
pub struct GalleryGroup {
    pub id: String,
    pub posted_at: u64,
    pub caption: String,
    /// Index into `images` of the version shown on the card (the latest one:
    /// Venox posts the fixed / post-processed version last).
    pub cover: usize,
    pub images: Vec<GalleryImage>,
}

fn load_images(connection: &Connection, files_prefix: &str) -> Result<Vec<GalleryImage>> {
    let mut stmt = connection.prepare(
        "SELECT id, message_id, caption, filename, width, height, animated, file, large, thumb, fingerprint
         FROM gallery_image ORDER BY CAST(message_id AS INTEGER), position",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(GalleryImage {
            id: r.get(0)?,
            message_id: r.get(1)?,
            posted_at: snowflake_ms(&r.get::<_, String>(1)?),
            caption: r.get(2)?,
            filename: r.get(3)?,
            width: r.get(4)?,
            height: r.get(5)?,
            animated: r.get::<_, i64>(6)? != 0,
            original: format!("{files_prefix}{}", r.get::<_, String>(7)?),
            url: format!("{files_prefix}{}", r.get::<_, String>(8)?),
            thumb: format!("{files_prefix}{}", r.get::<_, String>(9)?),
            fingerprint: r.get(10)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Pair scores never change for a pair of image ids, and the sliding match is
/// the expensive part of serving the gallery, so remember them.
static PAIR_SCORES: std::sync::LazyLock<std::sync::Mutex<HashMap<(String, String), f64>>> =
    std::sync::LazyLock::new(Default::default);

fn same_piece(a: &GalleryImage, b: &GalleryImage) -> Option<f64> {
    let key = if a.id < b.id {
        (a.id.clone(), b.id.clone())
    } else {
        (b.id.clone(), a.id.clone())
    };
    let cached = PAIR_SCORES.lock().unwrap().get(&key).copied();
    let s = cached.unwrap_or_else(|| {
        let s = similarity(&a.fingerprint, &b.fingerprint);
        PAIR_SCORES.lock().unwrap().insert(key, s);
        s
    });
    (s >= SAME_PIECE_MIN_SIMILARITY).then_some(s)
}

/// Groups images (oldest first) into pieces, newest piece first.
pub fn group_images(images: Vec<GalleryImage>) -> Vec<GalleryGroup> {
    let mut groups: Vec<Vec<GalleryImage>> = Vec::new();
    for img in images {
        if ONE_PIECE_MESSAGES.contains(&img.message_id.as_str()) {
            if let Some(g) = groups
                .iter_mut()
                .rev()
                .find(|g| g.iter().any(|o| o.message_id == img.message_id))
            {
                g.push(img);
                continue;
            }
        }
        let target = groups
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, g)| {
                let last = g.last().unwrap();
                img.posted_at.saturating_sub(last.posted_at) <= SAME_PIECE_WINDOW_MS
            })
            .filter_map(|(i, g)| {
                let best = g
                    .iter()
                    .filter_map(|o| same_piece(o, &img))
                    .fold(None, |m: Option<f64>, s| Some(m.map_or(s, |m| m.max(s))))?;
                Some((i, best))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i);
        match target {
            Some(i) => groups[i].push(img),
            None => groups.push(vec![img]),
        }
    }
    let mut out: Vec<GalleryGroup> = groups
        .into_iter()
        .map(|images| {
            let caption = images
                .iter()
                .map(|i| i.caption.as_str())
                .find(|c| !c.is_empty())
                .unwrap_or("")
                .to_string();
            GalleryGroup {
                id: images[0].id.clone(),
                posted_at: images[0].posted_at,
                caption,
                cover: images.len() - 1,
                images,
            }
        })
        .collect();
    out.sort_by(|a, b| b.posted_at.cmp(&a.posted_at));
    out
}

pub fn get_gallery(connection: &Connection, files_prefix: &str) -> Result<Vec<GalleryGroup>> {
    Ok(group_images(load_images(connection, files_prefix)?))
}

// --------------------------------------------------------------------- sync

pub async fn sync_once(
    client: &Client,
    token: &str,
    connection: &Arc<Mutex<Connection>>,
    dir: &Path,
    failed: &mut HashSet<String>,
) -> Result<()> {
    let messages = fetch_all_messages(client, token).await?;

    let mut wanted: HashMap<String, (Source, String)> = HashMap::new();
    for msg in &messages {
        let cap = caption(msg);
        for s in sources(msg) {
            wanted.insert(s.id.clone(), (s, cap.clone()));
        }
    }

    let known: HashMap<String, [String; 3]> = {
        let conn = connection.lock().await;
        let mut stmt = conn.prepare("SELECT id, file, large, thumb FROM gallery_image")?;
        stmt.query_map([], |r| Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?])))?
            .collect::<rusqlite::Result<_>>()?
    };

    // deleted on Discord -> deleted here
    for (id, files) in &known {
        if !wanted.contains_key(id) {
            for f in files {
                let _ = std::fs::remove_file(dir.join(f));
            }
            connection
                .lock()
                .await
                .execute("DELETE FROM gallery_image WHERE id = ?1", [id])?;
            println!("gallery: removed {id}");
        }
    }

    let mut added = 0;
    for (id, (src, cap)) in &wanted {
        if known.contains_key(id) {
            // captions can be edited
            connection.lock().await.execute(
                "UPDATE gallery_image SET caption = ?2 WHERE id = ?1 AND caption != ?2",
                params![id, cap],
            )?;
            continue;
        }
        if failed.contains(id) {
            continue;
        }
        let bytes = match client.get(&src.url).send().await.and_then(|r| r.error_for_status()) {
            Ok(r) => r.bytes().await?,
            Err(e) => {
                eprintln!("gallery: download {id} failed: {e}");
                continue; // retried next sync with a fresh signed URL
            }
        };
        let (id2, dir2) = (id.clone(), dir.to_path_buf());
        let processed =
            tokio::task::spawn_blocking(move || process(&bytes, &id2, &dir2)).await?;
        let p = match processed {
            Ok(p) => p,
            Err(e) => {
                eprintln!("gallery: skipping {id}: {e:#}");
                failed.insert(id.clone());
                continue;
            }
        };
        connection.lock().await.execute(
            "INSERT OR REPLACE INTO gallery_image
             (id, message_id, position, caption, filename, width, height, animated, file, large, thumb, fingerprint)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                id,
                src.message_id,
                src.position,
                cap,
                src.filename,
                p.width,
                p.height,
                src.animated,
                p.file,
                p.large,
                p.thumb,
                p.fingerprint
            ],
        )?;
        added += 1;
    }
    if added > 0 {
        println!("gallery: added {added} images");
    }
    Ok(())
}

pub fn spawn_sync(client: Client, connection: Arc<Mutex<Connection>>, dir: PathBuf) {
    let Ok(token) = std::env::var("DISCORD_BOT_TOKEN") else {
        eprintln!("gallery: DISCORD_BOT_TOKEN not set, gallery sync disabled");
        return;
    };
    tokio::spawn(async move {
        let mut failed = HashSet::new();
        let mut interval = tokio::time::interval(SYNC_INTERVAL);
        loop {
            interval.tick().await;
            if let Err(e) = sync_once(&client, &token, &connection, &dir, &mut failed).await {
                eprintln!("gallery: sync failed: {e:#}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(id: &str, msg: &str, w: u32, h: u32, fingerprint: Vec<u8>) -> GalleryImage {
        GalleryImage {
            id: id.into(),
            message_id: msg.into(),
            posted_at: snowflake_ms(msg),
            caption: String::new(),
            filename: String::new(),
            width: w,
            height: h,
            animated: false,
            original: String::new(),
            url: String::new(),
            thumb: String::new(),
            fingerprint,
        }
    }

    #[test]
    fn groups_variants_but_not_far_apart_or_different_pieces() {
        // 1 minute ≈ 60_000 << 22 in snowflake units
        let t0: u64 = 1_550_000_000_000_000_000;
        let min = 60_000u64 << 22;
        let s = |m: u64| (t0 + m * min).to_string();
        let piece = |seed: u32, noise: u32| -> Vec<u8> {
            let mut v = vec![32u8, 32];
            v.extend((0..32 * 32).map(|i: u32| ((i.wrapping_mul(seed) % 241) + (i * 7 % (noise + 1))) as u8));
            v
        };
        let a = piece(31, 0);
        let groups = group_images(vec![
            img("a", &s(0), 1000, 1000, a.clone()),
            img("b", &s(0), 1000, 1000, piece(31, 3)), // variant of a
            img("c", &s(5), 1000, 1000, piece(97, 0)), // different piece
            img("d", &s(9), 1001, 1000, piece(31, 5)), // late variant of a
            img("e", &s(60 * 24 * 3), 1000, 1000, a.clone()), // days later
            img("f", &s(60 * 24 * 3 + 1), 500, 1000, piece(53, 0)), // other piece
        ]);
        let ids: Vec<Vec<&str>> = groups
            .iter()
            .map(|g| g.images.iter().map(|i| i.id.as_str()).collect())
            .collect();
        assert_eq!(ids, vec![vec!["f"], vec!["e"], vec!["c"], vec!["a", "b", "d"]]);
    }

    /// White canvas with dark strokes placed by `seed`, like line art.
    fn drawing(seed: u32, w: u32, h: u32) -> image::RgbImage {
        let mut img = image::RgbImage::from_pixel(w, h, image::Rgb([255, 255, 255]));
        let mut r = seed;
        let mut next = |m: u32| {
            r = r.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (r >> 8) % m
        };
        for _ in 0..40 {
            let (x0, y0, len, vertical) = (next(w), next(h), 20 + next(120), next(2) == 0);
            for t in 0..len {
                for d in 0..4 {
                    let (x, y) = if vertical { (x0 + d, y0 + t) } else { (x0 + t, y0 + d) };
                    if x < w && y < h {
                        img.put_pixel(x, y, image::Rgb([30, 20, 40]));
                    }
                }
            }
        }
        img
    }

    #[test]
    fn crops_and_relights_match_but_other_drawings_do_not() {
        let base = drawing(7, 600, 400);
        let fp = |i: &image::RgbImage| fingerprint(&DynamicImage::ImageRgb8(i.clone()));
        // darker, blue-tinted, vignette-ish
        let mut relit = base.clone();
        for (x, _, p) in relit.enumerate_pixels_mut() {
            let f = 0.6 + 0.3 * (x as f32 / 600.0);
            *p = image::Rgb([(p[0] as f32 * f) as u8, (p[1] as f32 * f) as u8, (p[2] as f32 * f * 0.8 + 40.0).min(255.0) as u8]);
        }
        let crop = image::imageops::crop_imm(&base, 110, 0, 400, 400).to_image();
        let other = drawing(99, 600, 400);
        // the same line art as a transparent PNG (empty pixels stored black)
        let transparent = image::RgbaImage::from_fn(600, 400, |x, y| {
            let p = base.get_pixel(x, y);
            if p[0] == 255 { image::Rgba([0, 0, 0, 0]) } else { image::Rgba([p[0], p[1], p[2], 255]) }
        });
        let s_alpha = similarity(
            &fp(&base),
            &fingerprint(&DynamicImage::ImageRgb8(on_white(&DynamicImage::ImageRgba8(transparent)))),
        );
        assert!(s_alpha >= SAME_PIECE_MIN_SIMILARITY, "transparent {s_alpha}");
        let s_relit = similarity(&fp(&base), &fp(&relit));
        let s_crop = similarity(&fp(&base), &fp(&crop));
        let s_other = similarity(&fp(&base), &fp(&other));
        assert!(s_relit >= SAME_PIECE_MIN_SIMILARITY, "relit {s_relit}");
        assert!(s_crop >= SAME_PIECE_MIN_SIMILARITY, "crop {s_crop}");
        assert!(s_other < SAME_PIECE_MIN_SIMILARITY, "other {s_other}");
    }

    #[test]
    fn one_piece_messages_group_regardless_of_match() {
        let msg = ONE_PIECE_MESSAGES[0];
        let a: Vec<u8> = [vec![16u8, 16], (0..256u32).map(|i| (i * 31 % 251) as u8).collect()].concat();
        let b: Vec<u8> = [vec![16u8, 16], (0..256u32).map(|i| (i * 97 % 251) as u8).collect()].concat();
        let groups = group_images(vec![
            img("p1", msg, 440, 440, a),
            img("p2", msg, 860, 493, b),
        ]);
        assert_eq!(groups.len(), 1);
    }

    #[test]
    fn caption_cleanup() {
        let m: Message = serde_json::from_value(serde_json::json!({
            "id": "1", "type": 0,
            "content": "**requested** by <@42> in <#99> <:venox_heart:123>\n-# small https://x.y/z",
            "author": {"id": VENOX_USER_ID, "username": "lilvenox", "global_name": "LilVenox"},
            "mentions": [{"id": "42", "username": "kobo", "global_name": "Kobo"}]
        }))
        .unwrap();
        assert_eq!(caption(&m), "requested by @Kobo in another channel\nsmall");
    }

    /// Prints similarities for real images: `GALLERY_TUNE_DIR=dir cargo test tune -- --ignored --nocapture`
    /// where dir holds the downloaded attachments named by attachment id and
    /// `msgs.json` (a dump of the channel's messages) one level up.
    #[test]
    #[ignore]
    fn tune() {
        let dir = PathBuf::from(std::env::var("GALLERY_TUNE_DIR").unwrap());
        let msgs: Vec<Message> = serde_json::from_slice(
            &std::fs::read(dir.parent().unwrap().join("msgs.json")).unwrap(),
        )
        .unwrap();
        let mut images = Vec::new();
        for m in &msgs {
            for s in sources(m) {
                let Ok(bytes) = std::fs::read(dir.join(&s.id)) else { continue };
                let Ok(i) = image::load_from_memory(&bytes) else { continue };
                let (w, h) = i.dimensions();
                let mut g = img(&s.id, &s.message_id, w, h, fingerprint(&DynamicImage::ImageRgb8(on_white(&i))));
                g.caption = caption(m).chars().take(40).collect();
                images.push(g);
            }
        }
        images.sort_by_key(|i| (i.posted_at, i.id.clone()));
        // similarity of every image to the closest earlier image within the window
        for (k, a) in images.iter().enumerate() {
            let near = images[..k]
                .iter()
                .filter(|b| a.posted_at - b.posted_at <= SAME_PIECE_WINDOW_MS)
                .map(|b| (similarity(&a.fingerprint, &b.fingerprint), b.id.clone()))
                .max_by(|x, y| x.0.total_cmp(&y.0));
            println!("{} {:>4}x{:<4} {:?} {:?}", a.id, a.width, a.height, near, a.caption);
        }
        for g in group_images(images) {
            if g.images.len() > 1 {
                println!("GROUP {:?}: {:?}", g.caption, g.images.iter().map(|i| &i.id).collect::<Vec<_>>());
            }
        }
    }
}

