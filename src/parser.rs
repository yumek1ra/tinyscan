//! Разбор страницы https://t.me/s/<name>.

use regex::Regex;
use serde::Serialize;
use std::collections::HashSet;

pub struct Parsers {
    counter: Regex,
    post_id: Regex,
    title: Regex,
    text: Regex,
    tags: Regex,
    numeric_entity: Regex,
    description: Regex,
    views: Regex,
    date: Regex,
    text_attr: Regex,
    photo_tag: Regex,
    style_attr: Regex,
    style_url: Regex,
    style_w: Regex,
    style_h: Regex,
    video_tag: Regex,
    video_thumb: Regex,
    video_duration: Regex,
}

impl Default for Parsers {
    fn default() -> Self {
        Self::new()
    }
}

impl Parsers {
    pub fn new() -> Self {
        Self {
            counter: Regex::new(r#"(?s)counter_value">([^<]+)</span>\s*<span class="counter_type">([a-z]+)</span>"#).unwrap(),
            // group 1 — классы сообщения (там бывает service_message), 2 — канал, 3 — id
            post_id: Regex::new(r#"class="tgme_widget_message([^"]*)"\s+data-post="([A-Za-z0-9_]+)/(\d+)""#).unwrap(),
            title: Regex::new(r#"(?s)tgme_channel_info_header_title[^>]*>\s*<span[^>]*>(.*?)</span>"#).unwrap(),
            text: Regex::new(r#"(?s)tgme_widget_message_text[^>]*>(.*?)</div>"#).unwrap(),
            tags: Regex::new(r"<[^>]*>").unwrap(),
            numeric_entity: Regex::new(r"&#(\d+);").unwrap(),
            description: Regex::new(r#"(?s)tgme_channel_info_description[^>]*>(.*?)</div>"#).unwrap(),
            views: Regex::new(r#"(?s)tgme_widget_message_views[^>]*>([^<]*)<"#).unwrap(),
            date: Regex::new(r#"(?s)tgme_widget_message_date[^>]*>\s*<time[^>]*datetime="([^"]*)""#).unwrap(),
            photo_tag: Regex::new(r#"(?s)<a[^>]*tgme_widget_message_photo_wrap[^>]*>"#).unwrap(),
            style_attr: Regex::new(r#"(?s)style="([^"]*)""#).unwrap(),
            style_url: Regex::new(r#"url\(\s*[\x27"]?([^\x27")]+)[\x27"]?\s*\)"#).unwrap(),
            style_w: Regex::new(r"width:\s*(\d+)px").unwrap(),
            style_h: Regex::new(r"height:\s*(\d+)px").unwrap(),
            video_tag: Regex::new(r#"(?s)<video[^>]*?\ssrc="([^"]*)""#).unwrap(),
            video_thumb: Regex::new(r#"(?s)tgme_widget_message_(?:round)?video_thumb[^>]*?style="([^"]*)""#).unwrap(),
            video_duration: Regex::new(r#"(?s)video_duration[^>]*>([^<]*)<"#).unwrap(),
            text_attr: Regex::new(r#"(?s)tgme_widget_message_text([^>]*)>(.*?)</div>"#).unwrap(),
        }
    }

    pub fn clean(&self, html: &str, max_chars: usize) -> String {
        let no_tags = self.tags.replace_all(html, " ");
        let decoded = no_tags
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        let decoded = self.numeric_entity.replace_all(&decoded, |c: &regex::Captures| {
            c[1].parse::<u32>().ok().and_then(char::from_u32).map(String::from).unwrap_or_default()
        });
        let flat = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
        flat.chars().take(max_chars).collect()
    }
}

pub struct Hit {
    pub name: String,
    pub title: String,
    pub subs: Option<u64>, // None — счётчика в разметке нет (считаем 0)
    pub posts: usize,
    pub last_id: u64,
    pub snippet: String,
}

/// Some(Hit) только если на странице есть посты и подписчиков <= max_subs.
pub fn parse(p: &Parsers, name: &str, html: &str, max_subs: u64) -> Option<Hit> {
    let mut ids = HashSet::new();
    let mut last_id = 0u64;
    for c in p.post_id.captures_iter(html) {
        // «Канал создан», смена фото/названия и т.п. — служебные, не публикации
        if c[1].split_whitespace().any(|cl| cl == "service_message") {
            continue;
        }
        if !c[2].eq_ignore_ascii_case(name) {
            continue;
        }
        if let Ok(id) = c[3].parse::<u64>() {
            ids.insert(id);
            last_id = last_id.max(id);
        }
    }
    if ids.is_empty() {
        return None; // публикаций нет
    }

    let mut subs = None;
    for c in p.counter.captures_iter(html) {
        if c[2].starts_with("subscriber") {
            let raw: String = c[1].chars().filter(|ch| !ch.is_whitespace()).collect();
            // "1.2K" / "9.85M" не парсятся в число → считаем «много»
            subs = Some(raw.parse::<u64>().unwrap_or(u64::MAX));
            break;
        }
    }
    if subs.unwrap_or(0) > max_subs {
        return None;
    }

    let title = p
        .title
        .captures(html)
        .map(|c| p.clean(&c[1], 80))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| name.to_string());
    let snippet = p
        .text
        .captures_iter(html)
        .last()
        .map(|c| p.clean(&c[1], 120))
        .unwrap_or_default();

    Some(Hit { name: name.to_string(), title, subs, posts: ids.len(), last_id, snippet })
}

/// Предпросмотр канала (JSON отдаётся UI как есть).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ChannelPreview {
    pub name: String,
    pub url: String,
    pub title: String,
    pub description: Option<String>,
    pub subs: Option<u64>,
    /// unix-секунды момента загрузки страницы
    pub fetched_at: u64,
    /// новые первыми
    pub posts: Vec<PreviewPost>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PreviewPost {
    pub id: u64,
    pub date: Option<String>,
    pub text: String,
    pub views: Option<String>,
    /// photo | video | roundvideo | voice | document | sticker | poll | link
    pub media: Vec<String>,
    /// фото/видео/кружки с непрозрачными id (сырых URL здесь нет)
    pub media_items: Vec<MediaItem>,
    pub service: bool,
}

/// Фото/видео в посте. `id`/`thumb_id` — 16 hex, случайные на каждый разбор.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MediaItem {
    pub id: String,
    /// photo | video | roundvideo
    pub kind: String,
    pub thumb_id: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// строка как её отдаёт t.me ("0:12"), не число секунд
    pub duration: Option<String>,
}

/// Соответствие id -> URL для регистрации на сервере (наружу не отдаётся).
#[derive(Clone, Debug, PartialEq)]
pub struct MediaRef {
    pub id: String,
    pub url: String,
    /// photo | video | roundvideo (у превью-кадров — photo)
    pub kind: &'static str,
}

fn new_media_id() -> String {
    use rand::Rng;
    format!("{:016x}", rand::thread_rng().gen::<u64>())
}

/// Признаки медиа в разметке поста: (подстрока класса, имя).
const MEDIA_MARKERS: [(&str, &str); 9] = [
    ("tgme_widget_message_photo_wrap", "photo"),
    ("tgme_widget_message_video_wrap", "video"),
    ("tgme_widget_message_video_player", "video"),
    ("tgme_widget_message_roundvideo", "roundvideo"),
    ("tgme_widget_message_voice", "voice"),
    ("tgme_widget_message_document", "document"),
    ("tgme_widget_message_sticker", "sticker"),
    ("tgme_widget_message_poll", "poll"),
    ("tgme_widget_message_link_preview", "link"),
];

/// Разбор страницы t.me/s/<name> для предпросмотра: шапка канала и до `limit` последних постов.
/// Весь текст очищается от тегов (`clean`), наружу уходят только данные.
pub fn parse_preview(p: &Parsers, name: &str, html: &str, limit: usize, fetched_at: u64) -> ChannelPreview {
    parse_preview_with_media(p, name, html, limit, fetched_at).0
}

/// Как `parse_preview`, плюс список (id, URL, kind) для регистрации медиа только у оставшихся постов.
pub fn parse_preview_with_media(p: &Parsers, name: &str, html: &str, limit: usize, fetched_at: u64) -> (ChannelPreview, Vec<MediaRef>) {
    let mut refs_by_post: Vec<(u64, Vec<MediaRef>)> = Vec::new();
    // границы блоков постов: от одного data-post до следующего
    let starts: Vec<(usize, String, u64)> = p
        .post_id
        .captures_iter(html)
        .filter(|c| c[2].eq_ignore_ascii_case(name))
        .filter_map(|c| Some((c.get(0)?.start(), c[1].to_string(), c[3].parse::<u64>().ok()?)))
        .collect();
    let mut posts: Vec<PreviewPost> = Vec::new();
    let mut seen_ids = HashSet::new();
    for (i, (start, classes, id)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(html.len(), |s| s.0);
        if !seen_ids.insert(*id) {
            continue;
        }
        let block = &html[*start..end];
        let (media_items, refs) = extract_media(p, block);
        refs_by_post.push((*id, refs));
        let text = p
            .text_attr
            .captures_iter(block)
            .filter(|c| !c[1].contains("reply"))
            .last()
            .map(|c| p.clean(&c[2], 1000))
            .unwrap_or_default();
        posts.push(PreviewPost {
            id: *id,
            date: p.date.captures(block).map(|c| c[1].to_string()).filter(|d| !d.is_empty()),
            text,
            views: p.views.captures(block).map(|c| c[1].trim().to_string()).filter(|v| !v.is_empty()),
            media_items,
            media: {
                let mut m: Vec<String> = MEDIA_MARKERS.iter().filter(|(m, _)| block.contains(m)).map(|(_, n)| n.to_string()).collect();
                m.dedup();
                m
            },
            service: classes.split_whitespace().any(|cl| cl == "service_message"),
        });
    }
    posts.sort_by_key(|a| std::cmp::Reverse(a.id));
    posts.truncate(limit);

    let title = p.title.captures(html).map(|c| p.clean(&c[1], 200)).filter(|t| !t.is_empty()).unwrap_or_else(|| name.to_string());
    let description = p.description.captures(html).map(|c| p.clean(&c[1], 500)).filter(|d| !d.is_empty());
    // не более MAX_MEDIA_PER_PAGE медиа на страницу (новые посты в приоритете); подписи `media` остаются
    let mut budget = MAX_MEDIA_PER_PAGE;
    for post in &mut posts {
        post.media_items.truncate(budget);
        budget -= post.media_items.len();
    }
    let kept: HashSet<u64> = posts.iter().map(|x| x.id).collect();
    let live: HashSet<&str> = posts.iter().flat_map(|x| x.media_items.iter()).flat_map(|m| [Some(m.id.as_str()), m.thumb_id.as_deref()]).flatten().collect();
    let refs = refs_by_post.into_iter().filter(|(id, _)| kept.contains(id)).flat_map(|(_, r)| r).filter(|r| live.contains(r.id.as_str())).collect();
    let preview = ChannelPreview {
        name: name.to_string(),
        url: format!("https://t.me/{name}"),
        title,
        description,
        subs: parse_subs(p, html),
        fetched_at,
        posts,
    };
    (preview, refs)
}

/// URL и размеры из style="…background-image:url('…')…".
fn style_media(p: &Parsers, style: &str) -> Option<(String, Option<u32>, Option<u32>)> {
    let url = p.style_url.captures(style)?[1].replace("&amp;", "&");
    if !url.starts_with("http") {
        return None;
    }
    let num = |re: &Regex| re.captures(style).and_then(|c| c[1].parse::<u32>().ok());
    Some((url, num(&p.style_w), num(&p.style_h)))
}

/// Не более стольких фото/видео на пост и на страницу (остальные отбрасываются).
const MAX_MEDIA_PER_POST: usize = 10;
const MAX_MEDIA_PER_PAGE: usize = 100;

/// Фото, видео и кружки из блока поста в порядке следования в разметке (не более 10 на пост).
/// Один проход: позиции маркеров считаются один раз, дальше бинарный поиск.
fn extract_media(p: &Parsers, block: &str) -> (Vec<MediaItem>, Vec<MediaRef>) {
    let mut found: Vec<(usize, MediaItem, Vec<MediaRef>)> = Vec::new();
    for m in p.photo_tag.find_iter(block).take(MAX_MEDIA_PER_POST) {
        let Some(style) = p.style_attr.captures(m.as_str()).map(|c| c[1].to_string()) else { continue };
        let Some((url, w, h)) = style_media(p, &style) else { continue };
        let id = new_media_id();
        found.push((
            m.start(),
            MediaItem { id: id.clone(), kind: "photo".into(), thumb_id: None, width: w, height: h, duration: None },
            vec![MediaRef { id, url, kind: "photo" }],
        ));
    }
    let videos: Vec<(usize, String)> =
        p.video_tag.captures_iter(block).take(MAX_MEDIA_PER_POST).filter_map(|c| Some((c.get(0)?.start(), c[1].replace("&amp;", "&")))).collect();
    if !videos.is_empty() {
        let round_pos: Vec<usize> = block.match_indices("tgme_widget_message_roundvideo").map(|(i, _)| i).collect();
        let player_pos: Vec<usize> = block.match_indices("tgme_widget_message_video_player").map(|(i, _)| i).collect();
        // ближайший маркер строго левее pos
        let last_before = |v: &[usize], pos: usize| v.partition_point(|&x| x < pos).checked_sub(1).map(|i| v[i]);
        for (i, (pos, src)) in videos.iter().enumerate() {
            if !src.starts_with("http") {
                continue;
            }
            let prev = if i == 0 { 0 } else { videos[i - 1].0 };
            let next = videos.get(i + 1).map_or(block.len(), |v| v.0);
            let (last_round, last_vid) = (last_before(&round_pos, *pos), last_before(&player_pos, *pos));
            let kind: &'static str = if last_round.is_some() && last_round > last_vid { "roundvideo" } else { "video" };
            let thumb = p
                .video_thumb
                .captures_iter(&block[prev..*pos])
                .last()
                .or_else(|| p.video_thumb.captures(&block[*pos..next]))
                .and_then(|c| style_media(p, &c[1]));
            let duration = p
                .video_duration
                .captures(&block[*pos..next])
                .or_else(|| p.video_duration.captures_iter(&block[prev..*pos]).last())
                .map(|c| c[1].trim().to_string())
                .filter(|d| !d.is_empty());
            let id = new_media_id();
            let mut refs = vec![MediaRef { id: id.clone(), url: src.clone(), kind }];
            let (mut thumb_id, mut w, mut h) = (None, None, None);
            if let Some((url, tw, th)) = thumb {
                let tid = new_media_id();
                refs.push(MediaRef { id: tid.clone(), url, kind: "photo" });
                (thumb_id, w, h) = (Some(tid), tw, th);
            }
            found.push((*pos, MediaItem { id, kind: kind.into(), thumb_id, width: w, height: h, duration }, refs));
        }
    }
    found.sort_by_key(|(pos, _, _)| *pos);
    found.truncate(MAX_MEDIA_PER_POST);
    let mut items = Vec::new();
    let mut refs = Vec::new();
    for (_, item, r) in found {
        items.push(item);
        refs.extend(r);
    }
    (items, refs)
}

/// Счётчик подписчиков как в `parse`: "1.2K" и т.п. не числа -> u64::MAX.
fn parse_subs(p: &Parsers, html: &str) -> Option<u64> {
    for c in p.counter.captures_iter(html) {
        if c[2].starts_with("subscriber") {
            let raw: String = c[1].chars().filter(|ch| !ch.is_whitespace()).collect();
            return Some(raw.parse::<u64>().unwrap_or(u64::MAX));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(subs: &str, posts: &[u64]) -> String {
        let mut h = format!(
            r#"<div class="tgme_channel_info_header_title"><span dir="auto">Test &amp; Co</span></div>
<div class="tgme_channel_info_counters"><div class="tgme_channel_info_counter"><span class="counter_value">{subs}</span> <span class="counter_type">subscribers</span></div></div>"#
        );
        for id in posts {
            h += &format!(
                r#"<div class="tgme_widget_message_wrap"><div class="tgme_widget_message" data-post="mychan/{id}"><div class="tgme_widget_message_text js-message_text" dir="auto">hello <b>world</b> {id}</div></div></div>"#
            );
        }
        h
    }

    #[test]
    fn small_channel_with_posts_is_hit() {
        let p = Parsers::new();
        let h = parse(&p, "mychan", &page("7", &[1, 2, 3]), 10).unwrap();
        assert_eq!((h.subs, h.posts, h.last_id), (Some(7), 3, 3));
        assert_eq!(h.title, "Test & Co");
        assert_eq!(h.snippet, "hello world 3");
    }

    #[test]
    fn numeric_entities_are_decoded() {
        assert_eq!(Parsers::new().clean("JUNE&#33; &#9829;", 50), "JUNE! ♥");
    }

    #[test]
    fn too_many_subscribers_is_miss() {
        let p = Parsers::new();
        assert!(parse(&p, "mychan", &page("11", &[1]), 10).is_none());
        assert!(parse(&p, "mychan", &page("1.2K", &[1]), 10).is_none());
        assert!(parse(&p, "mychan", &page("9.85M", &[1]), 10).is_none());
    }

    fn service(id: u64, extra: &str) -> String {
        format!(
            r#"<div class="tgme_widget_message_wrap"><div class="tgme_widget_message text_not_supported_wrap service_message{extra} js-widget_message" data-post="mychan/{id}"></div></div>"#
        )
    }

    #[test]
    fn channel_created_alone_is_not_a_publication() {
        let p = Parsers::new();
        let html = page("3", &[]) + &service(1, "");
        assert!(parse(&p, "mychan", &html, 10).is_none());
    }

    #[test]
    fn service_messages_are_not_counted_among_posts() {
        let p = Parsers::new();
        // 1 — создан, 2 — настоящий пост, 3 — смена фото
        let html = page("3", &[2]) + &service(1, "") + &service(3, " service_message_photo");
        let h = parse(&p, "mychan", &html, 10).unwrap();
        assert_eq!((h.posts, h.last_id), (1, 2));
    }

    #[test]
    fn no_posts_is_miss() {
        let p = Parsers::new();
        assert!(parse(&p, "mychan", &page("3", &[]), 10).is_none());
    }

    fn msg(id: u64, classes: &str, date: Option<&str>, text: &str, views: Option<&str>, media: &str) -> String {
        let date = date.map_or(String::new(), |d| format!(r#"<a class="tgme_widget_message_date" href="https://t.me/mychan/{id}"><time datetime="{d}" class="time">x</time></a>"#));
        let views = views.map_or(String::new(), |v| format!(r#"<span class="tgme_widget_message_views">{v}</span>"#));
        let text = if text.is_empty() { String::new() } else { format!(r#"<div class="tgme_widget_message_text js-message_text" dir="auto">{text}</div>"#) };
        format!(r#"<div class="tgme_widget_message_wrap"><div class="tgme_widget_message{classes}" data-post="mychan/{id}">{media}{text}<div class="tgme_widget_message_footer">{views}{date}</div></div></div>"#)
    }

    fn preview_page() -> String {
        let mut h = page("12", &[]);
        h += r#"<div class="tgme_channel_info_description">About <b>us</b> &amp; them</div>"#;
        h += &msg(1, " text_not_supported_wrap service_message js-widget_message", None, "Channel created", None, "");
        h += &msg(2, " js-widget_message", Some("2024-05-01T10:00:00+00:00"), "first <i>post</i>", Some("1.2K"), r#"<a class="tgme_widget_message_photo_wrap" href="x"></a>"#);
        h += &msg(3, " js-widget_message", None, &"x".repeat(1500), None, r#"<div class="tgme_widget_message_video_wrap"></div><div class="tgme_widget_message_voice"></div><a class="tgme_widget_message_link_preview"></a>"#);
        h += &msg(4, " js-widget_message", Some("2024-05-03T10:00:00+00:00"), "", Some("7"), r#"<div class="tgme_widget_message_poll"></div><div class="tgme_widget_message_sticker_wrap"></div>"#);
        h
    }

    #[test]
    fn preview_orders_newest_first_and_respects_limit() {
        let p = Parsers::new();
        let v = parse_preview(&p, "mychan", &preview_page(), 20, 5);
        assert_eq!(v.posts.iter().map(|x| x.id).collect::<Vec<_>>(), vec![4, 3, 2, 1]);
        assert_eq!(parse_preview(&p, "mychan", &preview_page(), 2, 5).posts.len(), 2);
        assert_eq!((v.name.as_str(), v.url.as_str(), v.title.as_str(), v.subs, v.fetched_at), ("mychan", "https://t.me/mychan", "Test & Co", Some(12), 5));
    }

    #[test]
    fn preview_extracts_fields_media_and_service() {
        let p = Parsers::new();
        let v = parse_preview(&p, "mychan", &preview_page(), 20, 0);
        assert_eq!(v.description.as_deref(), Some("About us & them"));
        let by = |id: u64| v.posts.iter().find(|x| x.id == id).unwrap();
        assert!(by(1).service && by(1).text == "Channel created" && by(1).date.is_none() && by(1).views.is_none());
        assert_eq!(by(2).text, "first post");
        assert_eq!(by(2).date.as_deref(), Some("2024-05-01T10:00:00+00:00"));
        assert_eq!(by(2).views.as_deref(), Some("1.2K"));
        assert_eq!(by(2).media, vec!["photo"]);
        assert!(!by(2).service);
        assert_eq!(by(3).text.chars().count(), 1000, "текст обрезается до 1000");
        assert_eq!(by(3).media, vec!["video", "voice", "link"]);
        assert_eq!(by(4).text, "");
        assert_eq!(by(4).media, vec!["sticker", "poll"]);
        assert_eq!(by(4).views.as_deref(), Some("7"));
    }

    #[test]
    fn preview_without_description_dates_and_with_other_channel_posts() {
        let p = Parsers::new();
        let html = page("3", &[5]) + &msg(9, "", None, "t", None, "").replace("mychan/9", "other/9");
        let v = parse_preview(&p, "mychan", &html, 10, 0);
        assert_eq!(v.description, None);
        assert_eq!(v.posts.len(), 1);
        assert_eq!(v.posts[0].id, 5);
        assert!(v.posts[0].date.is_none() && v.posts[0].media.is_empty());
        assert!(parse_preview(&p, "mychan", "<html></html>", 10, 0).posts.is_empty());
    }

    #[test]
    fn preview_long_description_is_cut_and_reply_text_is_not_the_post_text() {
        let p = Parsers::new();
        let html = page("3", &[]) + &format!(r#"<div class="tgme_channel_info_description">{}</div>"#, "d".repeat(900))
            + r#"<div class="tgme_widget_message" data-post="mychan/7"><div class="tgme_widget_message_text js-message_reply_text">quoted</div><div class="tgme_widget_message_text js-message_text">real</div></div>"#;
        let v = parse_preview(&p, "mychan", &html, 10, 0);
        assert_eq!(v.description.unwrap().chars().count(), 500);
        assert_eq!(v.posts[0].text, "real");
    }

    fn media_block(id: u64, inner: &str) -> String {
        format!(r#"<div class="tgme_widget_message_wrap"><div class="tgme_widget_message js-widget_message" data-post="mychan/{id}">{inner}</div></div>"#)
    }

    const PHOTO: &str = r#"<a class="tgme_widget_message_photo_wrap 5 js-message_photo" href="https://t.me/mychan/2" style="width:800px;height:600px;background-image:url('https://cdn4.telesco.pe/file/a.jpg?token=SECRET&amp;x=1')"></a>"#;
    const VIDEO: &str = r#"<a class="tgme_widget_message_video_player js-message_video_player" href="x"><i class="tgme_widget_message_video_thumb" style="background-image:url('https://cdn4.telesco.pe/file/t.jpg')"></i><video src="https://cdn4.telesco.pe/file/v.mp4?token=T" class="tgme_widget_message_video js-message_video" width="100%"></video><time class="message_video_duration js-message_video_duration">0:12</time></a>"#;
    const ROUND: &str = r#"<div class="tgme_widget_message_roundvideo_wrap js-message_roundvideo_wrap"><div class="tgme_widget_message_roundvideo_player js-message_roundvideo_player"><i class="tgme_widget_message_roundvideo_thumb" style="background-image:url('https://cdn4.telesco.pe/file/r.jpg')"></i><video src="https://cdn4.telesco.pe/file/r.mp4" class="tgme_widget_message_roundvideo js-message_roundvideo"></video><time class="message_video_duration">0:05</time></div></div>"#;

    #[test]
    fn media_items_photo_video_round_and_none() {
        let p = Parsers::new();
        let html = page("5", &[]) + &media_block(1, "") + &media_block(2, PHOTO) + &media_block(3, VIDEO) + &media_block(4, ROUND) + &media_block(5, &format!("{PHOTO}{PHOTO}"));
        let (v, refs) = parse_preview_with_media(&p, "mychan", &html, 20, 0);
        let by = |id: u64| v.posts.iter().find(|x| x.id == id).unwrap();
        assert!(by(1).media_items.is_empty());
        let ph = &by(2).media_items[0];
        assert_eq!((ph.kind.as_str(), ph.width, ph.height, ph.thumb_id.is_none()), ("photo", Some(800), Some(600), true));
        assert_eq!(ph.id.len(), 16);
        assert!(ph.id.bytes().all(|b| b.is_ascii_hexdigit()));
        let vi = &by(3).media_items[0];
        assert_eq!((vi.kind.as_str(), vi.duration.as_deref()), ("video", Some("0:12")));
        assert!(vi.thumb_id.is_some());
        let ri = &by(4).media_items[0];
        assert_eq!((ri.kind.as_str(), ri.duration.as_deref()), ("roundvideo", Some("0:05")));
        assert!(ri.thumb_id.is_some());
        assert_eq!(by(5).media_items.len(), 2);
        assert_ne!(by(5).media_items[0].id, by(5).media_items[1].id);
        // реестр: &amp; в URL раскодирован, видео и кадры зарегистрированы
        let url_of = |id: &str| refs.iter().find(|r| r.id == id).map(|r| r.url.clone()).unwrap();
        assert_eq!(url_of(&ph.id), "https://cdn4.telesco.pe/file/a.jpg?token=SECRET&x=1");
        assert_eq!(url_of(&vi.id), "https://cdn4.telesco.pe/file/v.mp4?token=T");
        assert_eq!(url_of(vi.thumb_id.as_ref().unwrap()), "https://cdn4.telesco.pe/file/t.jpg");
        assert_eq!(refs.iter().find(|r| r.id == ri.id).unwrap().kind, "roundvideo");
        assert_eq!(refs.len(), 1 + 2 + 2 + 2);
        // в JSON сырых URL нет
        let json = serde_json::to_string(&v).unwrap();
        assert!(!json.contains("telesco.pe") && !json.contains("SECRET"), "{json}");
    }

    #[test]
    fn media_items_agree_with_media_captions_and_limit_cuts_refs() {
        let p = Parsers::new();
        let html = page("5", &[]) + &media_block(2, PHOTO) + &media_block(3, VIDEO) + &media_block(4, &format!("{VIDEO}{PHOTO}"));
        let (v, refs) = parse_preview_with_media(&p, "mychan", &html, 20, 0);
        for post in &v.posts {
            let kinds: HashSet<&str> = post.media_items.iter().map(|m| if m.kind == "photo" { "photo" } else if m.kind == "video" { "video" } else { "roundvideo" }).collect();
            for k in kinds {
                assert!(post.media.iter().any(|c| c == k), "media {:?} не содержит {k}", post.media);
            }
        }
        let (v1, refs1) = parse_preview_with_media(&p, "mychan", &html, 1, 0);
        assert_eq!(v1.posts.len(), 1);
        assert_eq!(refs1.len(), 3, "только медиа оставшегося поста: видео+кадр и фото");
        assert!(refs.len() > refs1.len());
        // id случайны на каждый разбор
        let (v2, _) = parse_preview_with_media(&p, "mychan", &html, 1, 0);
        assert_ne!(v1.posts[0].media_items[0].id, v2.posts[0].media_items[0].id);
    }

    #[test]
    fn media_items_are_capped_and_parsing_is_linear() {
        let p = Parsers::new();
        // ~2 МБ: десятки тысяч <video src> в одном посте
        let one = r#"<video src="https://cdn4.telesco.pe/file/a.mp4" class="v"></video>"#;
        let inner = one.repeat(2_000_000 / one.len());
        let html = page("5", &[]) + &media_block(1, &inner);
        let t = std::time::Instant::now();
        let (v, refs) = parse_preview_with_media(&p, "mychan", &html, 20, 0);
        assert!(t.elapsed() < std::time::Duration::from_secs(5), "разбор занял {:?}", t.elapsed());
        assert_eq!(v.posts[0].media_items.len(), 10);
        assert_eq!(refs.len(), 10);

        // 30 постов по 10 фото: на страницу не больше 100
        let mut many = page("5", &[]);
        for id in 1..=30 {
            many += &media_block(id, &PHOTO.repeat(10));
        }
        let (v, refs) = parse_preview_with_media(&p, "mychan", &many, 20, 0);
        assert_eq!(v.posts.iter().map(|x| x.media_items.len()).sum::<usize>(), 100);
        assert_eq!(refs.len(), 100);
        assert!(v.posts.iter().all(|x| x.media.is_empty() || x.media == vec!["photo"]), "подписи остаются");
        assert_eq!(v.posts[0].media_items.len(), 10, "новые посты в приоритете");
    }
}
