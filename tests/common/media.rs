//! Мок CDN и генерация страниц t.me с медиа для тестов медиа-прокси.

use super::*;

pub const CDN_SECRET: &str = "SECRET_CDN_TOKEN";

/// Детерминированное тело файла по пути (для сравнения байт-в-байт).
pub fn cdn_bytes(path: &str) -> Vec<u8> {
    let seed = path.bytes().fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    (0..1500u32).map(|i| (i.wrapping_mul(seed | 1).wrapping_add(i >> 3) % 251) as u8).collect()
}

#[derive(Clone, Debug)]
pub struct CdnReq {
    pub path_and_query: String,
    pub has_referer: bool,
    pub has_cookie: bool,
}

pub struct CdnState {
    latency: Duration,
    reqs: Mutex<Vec<CdnReq>>,
    cur: AtomicUsize,
    max_cur: AtomicUsize,
}

pub struct CdnMock {
    pub base: String,
    /// host:port для TSC_ALLOW_TEST_MEDIA_HOST
    pub host: String,
    st: Arc<CdnState>,
}

impl CdnMock {
    /// Пути: /file/x.jpg|x.mp4 — нормальные файлы; html.jpg, svg.jpg, wrongtype.jpg, limited.jpg (429),
    /// missing.jpg (404), redirect.jpg (302), slow.jpg (25 с), big-<МБ>-<cl|chunk>.<jpg|mp4>.
    pub async fn start(latency_ms: u64) -> CdnMock {
        let st = Arc::new(CdnState { latency: Duration::from_millis(latency_ms), reqs: Mutex::new(Vec::new()), cur: AtomicUsize::new(0), max_cur: AtomicUsize::new(0) });
        let base = spawn_server(Router::new().fallback(cdn_handler).with_state(st.clone())).await;
        let host = base.trim_start_matches("http://").to_string();
        CdnMock { base, host, st }
    }

    pub fn requests(&self) -> Vec<CdnReq> {
        self.st.reqs.lock().unwrap().clone()
    }

    pub fn total(&self) -> usize {
        self.st.reqs.lock().unwrap().len()
    }

    pub fn hits(&self, path: &str) -> usize {
        self.requests().iter().filter(|r| r.path_and_query.split('?').next() == Some(path)).count()
    }

    pub fn max_concurrent(&self) -> usize {
        self.st.max_cur.load(SeqCst)
    }
}

struct Dec(Arc<CdnState>);

impl Drop for Dec {
    fn drop(&mut self) {
        self.0.cur.fetch_sub(1, SeqCst);
    }
}

async fn cdn_handler(State(st): State<Arc<CdnState>>, uri: Uri, headers: axum::http::HeaderMap) -> Response {
    st.reqs.lock().unwrap().push(CdnReq {
        path_and_query: uri.path_and_query().map(|p| p.to_string()).unwrap_or_default(),
        has_referer: headers.contains_key(header::REFERER),
        has_cookie: headers.contains_key(header::COOKIE),
    });
    let cur = st.cur.fetch_add(1, SeqCst) + 1;
    st.max_cur.fetch_max(cur, SeqCst);
    let _dec = Dec(st.clone());
    if !st.latency.is_zero() {
        tokio::time::sleep(st.latency).await;
    }
    let path = uri.path().to_string();
    let name = path.rsplit('/').next().unwrap_or("").to_string();
    let ct_of = |n: &str| if n.ends_with(".mp4") { "video/mp4" } else { "image/jpeg" };
    match name.as_str() {
        "html.jpg" => ([(header::CONTENT_TYPE, "text/html")], "<html>not an image</html>").into_response(),
        "svg.jpg" => ([(header::CONTENT_TYPE, "image/svg+xml")], "<svg xmlns='x'><script>1</script></svg>").into_response(),
        "wrongtype.jpg" => ([(header::CONTENT_TYPE, "video/mp4")], cdn_bytes(&path)).into_response(),
        "limited.jpg" => (StatusCode::TOO_MANY_REQUESTS, [(HeaderName::from_static("retry-after"), "2")], "slow down").into_response(),
        "missing.jpg" => StatusCode::NOT_FOUND.into_response(),
        "redirect.jpg" => (StatusCode::FOUND, [(header::LOCATION, format!("http://127.0.0.1:1/x?token={CDN_SECRET}"))]).into_response(),
        "slow.jpg" => {
            tokio::time::sleep(Duration::from_secs(25)).await;
            ([(header::CONTENT_TYPE, "image/jpeg")], cdn_bytes(&path)).into_response()
        }
        n if n.starts_with("big-") => {
            let parts: Vec<&str> = n.trim_start_matches("big-").split(['-', '.']).collect();
            let mb: usize = parts[0].parse().unwrap();
            let chunked = parts[1] == "chunk";
            let chunks = (0..mb).map(|_| Ok::<_, std::io::Error>(Bytes::from(vec![0u8; 1 << 20])));
            let body = axum::body::Body::from_stream(tokio_stream::iter(chunks));
            let mut resp = Response::new(body);
            resp.headers_mut().insert(header::CONTENT_TYPE, ct_of(n).parse().unwrap());
            if !chunked {
                resp.headers_mut().insert(header::CONTENT_LENGTH, (mb << 20).to_string().parse().unwrap());
            }
            resp
        }
        n => ([(header::CONTENT_TYPE, ct_of(n))], cdn_bytes(&path)).into_response(),
    }
}

/// Элемент тестовой страницы t.me с медиа (путь на CDN).
pub enum MediaSpec {
    Photo(String),
    Video(String),
}

/// Страница t.me/s с постами 1..N; пост i+1 содержит `specs[i]`. Ссылки ведут на `cdn` с «?token=SECRET_CDN_TOKEN».
pub fn media_page(cdn: &str, specs: &[MediaSpec]) -> String {
    let mut h = String::from(
        "<html><body><div class=\"tgme_channel_info_header_title\"><span>Media</span></div>\n<div class=\"tgme_channel_info_counter\"><span class=\"counter_value\">2</span> <span class=\"counter_type\">subscribers</span></div>\n",
    );
    for (i, s) in specs.iter().enumerate() {
        let id = i + 1;
        let inner = match s {
            MediaSpec::Photo(p) => format!(
                "<a class=\"tgme_widget_message_photo_wrap 5 js-message_photo\" href=\"https://t.me/{{{{NAME}}}}/{id}\" style=\"width:{}px;height:{}px;background-image:url('{cdn}{p}?token={CDN_SECRET}&amp;x=1')\"></a>",
                100 + id,
                50 + id
            ),
            MediaSpec::Video(p) => format!(
                "<a class=\"tgme_widget_message_video_player js-message_video_player\" href=\"x\"><i class=\"tgme_widget_message_video_thumb\" style=\"width:320px;height:240px;background-image:url('{cdn}/file/thumb.jpg?token={CDN_SECRET}')\"></i><video src=\"{cdn}{p}?token={CDN_SECRET}\" class=\"tgme_widget_message_video js-message_video\" width=\"100%\"></video><time class=\"message_video_duration js-message_video_duration\">0:12</time></a>"
            ),
        };
        h.push_str(&format!(
            "<div class=\"tgme_widget_message_wrap\"><div class=\"tgme_widget_message js-widget_message\" data-post=\"{{{{NAME}}}}/{id}\">{inner}</div></div>\n"
        ));
    }
    h.push_str("</body></html>");
    h
}

/// Поиск произвольной строки в наборе источников (источник, текст).
pub fn find_needle(sources: &[(String, String)], needle: &str) -> Option<String> {
    sources.iter().find(|(_, t)| t.contains(needle)).map(|(n, _)| n.clone())
}

/// Все места, где мог бы показаться секрет: ответы клиента, SSE, файлы data-dir (кроме .env), stdout/stderr сервера.
pub fn leak_sources(srv: &Server, sse: &Sse) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = srv.recorded().into_iter().map(|(l, t)| (format!("response {l}"), t)).collect();
    v.extend(sse.seen.iter().map(|e| (format!("sse {}", e.event), e.data.clone())));
    for e in std::fs::read_dir(&srv.dir).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name != ".env" && e.path().is_file() {
            v.push((format!("file {name}"), String::from_utf8_lossy(&std::fs::read(e.path()).unwrap()).into_owned()));
        }
    }
    v.push(("server stdout".into(), srv.stdout()));
    v.push(("server stderr".into(), srv.stderr()));
    v
}
