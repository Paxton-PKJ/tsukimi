use std::{
    collections::BTreeMap,
    time::Duration,
};

use reqwest::{
    header::{
        HeaderName,
        HeaderValue,
        LOCATION,
        RANGE,
    },
    redirect::Policy,
};
use url::{
    Url,
    form_urlencoded,
};

use super::{
    ReqClient,
    jellyfin_client::Session,
    structs::MediaSource,
};

/// An address opened by the player, with headers scoped to this media file.
pub struct DirectMedia {
    pub url: String,
    pub headers: Vec<String>,
}

impl DirectMedia {
    fn parse(text: &str, source: &MediaSource) -> Option<Self> {
        let mut headers = BTreeMap::new();
        let mut lines = text.trim_start_matches('\u{feff}').lines().map(str::trim);
        let line = lines.find(|line| {
            if let Some(option) = line.strip_prefix("#EXTVLCOPT:")
                && let Some((key, value)) = option.split_once('=')
            {
                match key {
                    "http-user-agent" => Self::insert_header(&mut headers, "User-Agent", value),
                    "http-referrer" | "http-referer" => {
                        Self::insert_header(&mut headers, "Referer", value)
                    }
                    _ => {}
                }
            }
            !line.is_empty() && !line.starts_with('#')
        })?;

        // Split Kodi-style options before parsing the URL. Only decode the header suffix,
        // since decoding and rebuilding a signed query string can invalidate its signature.
        let (address, options) = line
            .split_once('|')
            .filter(|(_, options)| options.contains('='))
            .unwrap_or((line, ""));
        let address = address.trim();
        let (scheme, authority) = address.split_once("://")?;
        if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            || authority.starts_with(['/', '\\'])
            || address.chars().any(char::is_control)
        {
            return None;
        }
        let url = Url::parse(address).ok()?;
        for (name, value) in form_urlencoded::parse(options.as_bytes()) {
            Self::insert_header(&mut headers, &name, &value);
        }
        // PlaybackInfo can supply fresher credentials than the STRM file.
        if let Some(required) = &source.required_http_headers {
            for (name, value) in required {
                Self::insert_header(&mut headers, name, value);
            }
        }
        Some(Self {
            url: url.into(),
            headers: headers
                .into_iter()
                .map(|(name, value)| format!("{name}: {value}"))
                .collect(),
        })
    }

    fn insert_header(headers: &mut BTreeMap<String, String>, name: &str, value: &str) {
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            return;
        };
        // Leave transport framing, seeking and media server authentication to their owners.
        if matches!(
            name.as_str(),
            "host"
                | "range"
                | "connection"
                | "content-length"
                | "transfer-encoding"
                | "x-emby-token"
                | "x-emby-authorization"
        ) || value.is_empty()
            || HeaderValue::from_str(value).is_err()
        {
            return;
        }
        headers.insert(name.to_string(), value.to_owned());
    }
}

impl MediaSource {
    pub fn is_strm(&self) -> bool {
        self.strm_url.is_some()
            || self
                .container
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("strm"))
            || self.path.as_deref().is_some_and(|path| {
                path.trim()
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("strm"))
            })
    }

    pub fn direct_media(&self) -> Option<DirectMedia> {
        for value in [&self.strm_url, &self.path, &self.direct_play_url]
            .into_iter()
            .flatten()
        {
            if let Some(media) = DirectMedia::parse(value, self) {
                return Some(media);
            }
        }
        // Relative DirectStreamUrl values are server routes, not external media.
        if (self.is_strm() || self.path.is_none())
            && let Some(stream) = self.direct_stream_url.as_deref()
            && let Some(media) = DirectMedia::parse(stream, self)
        {
            return Some(media);
        }

        // Keep non-HTTP network streams (e.g. Live TV), but never open a server's
        // Windows drive path or file:// URI as a local file on the client.
        if !self.is_strm()
            && let Some(path) = &self.path
            && let Ok(url) = Url::parse(path)
            && url.scheme().len() > 1
            && !matches!(url.scheme(), "file" | "http" | "https")
            && url.has_host()
        {
            return Some(DirectMedia {
                url: path.clone(),
                headers: vec![],
            });
        }
        None
    }
}

impl Session {
    /// Some servers expose only the library's .strm path. Read the selected item's
    /// small pointer file if permitted, without forwarding server credentials on redirects.
    pub async fn read_strm(&self, item_id: &str, source: &MediaSource) -> Option<DirectMedia> {
        const LIMIT: usize = 64 * 1024;
        let (base, headers) = self.url_headers.as_ref()?;
        let mut url = base.clone();
        let id = source.item_id.as_deref().unwrap_or(item_id);
        url.path_segments_mut()
            .ok()?
            .pop_if_empty()
            .extend(["Items", id, "Download"]);
        url.query_pairs_mut()
            .append_pair("MediaSourceId", &source.id);
        let client = ReqClient::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .ok()?;
        let mut response = client
            .get(url)
            .headers(headers.clone())
            .header(RANGE, format!("bytes=0-{}", LIMIT - 1))
            .send()
            .await
            .ok()?;
        if response.status().is_redirection() {
            let location = response.headers().get(LOCATION)?.to_str().ok()?;
            return DirectMedia::parse(location, source);
        }
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|size| size > LIMIT as u64)
        {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if bytes.len() + chunk.len() > LIMIT {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        DirectMedia::parse(std::str::from_utf8(&bytes).ok()?, source)
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderMap;
    use serde_json::json;
    use tokio::{
        io::{
            AsyncBufReadExt,
            AsyncWriteExt,
            BufReader,
        },
        net::TcpListener,
    };

    use super::*;

    #[test]
    fn emby_pipe_headers_preserve_signed_query_and_merge_by_name() {
        let source: MediaSource = serde_json::from_value(json!({
            "Id": "mediasource_5", "ItemId": "5", "Container": "strm",
            "Path": "https://cdn.example/a.mp4?sig=a%2Bb+c&x=1&x=2|User-Agent=Old&Referer=https%3A%2F%2Fsite.example%2F&Cookie=a%3Db%3B%20c%3Dd",
            "RequiredHttpHeaders": {"user-agent": "New, Version 1", "X-Test": "v"},
            "MediaStreams": []
        })).unwrap();
        let media = source.direct_media().unwrap();
        assert_eq!(media.url, "https://cdn.example/a.mp4?sig=a%2Bb+c&x=1&x=2");
        assert_eq!(
            media.headers,
            [
                "cookie: a=b; c=d",
                "referer: https://site.example/",
                "user-agent: New, Version 1",
                "x-test: v"
            ]
        );
    }

    #[test]
    fn accepts_alternate_http_fields_and_unprobed_sources() {
        for field in ["StrmUrl", "DirectPlayUrl", "DirectStreamUrl"] {
            let source: MediaSource = serde_json::from_value(json!({
                "Id": "a", "Path": "D:\\Videos\\a.STRM", (field): "https://cdn.example/movie"
            }))
            .unwrap();
            assert!(source.is_strm());
            assert_eq!(
                source.direct_media().unwrap().url,
                "https://cdn.example/movie"
            );
        }
    }

    #[test]
    fn pointer_text_handles_bom_comments_and_vlc_options() {
        let source: MediaSource = serde_json::from_value(json!({"Id":"a"})).unwrap();
        let media = DirectMedia::parse(
            "\u{feff}#EXTM3U\r\n#EXTVLCOPT:http-user-agent=Player\r\n#EXTVLCOPT:http-referrer=https://example.org/\r\n\r\n https://example.org/v.mkv \r\n",
            &source
        ).unwrap();
        assert_eq!(media.url, "https://example.org/v.mkv");
        assert_eq!(
            media.headers,
            ["referer: https://example.org/", "user-agent: Player"]
        );
    }

    #[test]
    fn invalid_headers_cannot_add_extra_fields_or_override_transport() {
        let source: MediaSource = serde_json::from_value(json!({
            "Id": "a", "Path": "http://cdn.example/file|X-Foo=a%0D%0ABad%3A%20yes&Host=bad&Range=bad",
            "RequiredHttpHeaders": {"Bad Name":"a", "X-Emby-Token":"private", "Authorization":"Bearer abc"}
        })).unwrap();
        assert_eq!(
            source.direct_media().unwrap().headers,
            ["authorization: Bearer abc"]
        );
    }

    #[test]
    fn local_paths_and_relative_streams_stay_on_server() {
        for path in [
            "/server/file.strm",
            r"C:\Videos\film.mkv",
            "file:///etc/passwd",
            "https://",
            "http:///broken",
            "# no media",
        ] {
            let source: MediaSource = serde_json::from_value(json!({
                "Id": "a", "Path": path, "DirectStreamUrl": "/Videos/a/stream?static=true"
            }))
            .unwrap();
            assert!(source.direct_media().is_none(), "{path}");
        }
    }

    #[test]
    fn live_tv_retains_non_http_path_without_http_credentials() {
        let source: MediaSource = serde_json::from_value(json!({
            "Id": "a", "LiveStreamId": "b", "Path": "rtsp://example.org/live", "RequiredHttpHeaders": {"Cookie": "abc"}
        })).unwrap();
        let media = source.direct_media().unwrap();
        assert_eq!(media.url, "rtsp://example.org/live");
        assert!(media.headers.is_empty());
    }

    #[tokio::test]
    async fn reads_only_the_selected_pointer_and_does_not_follow_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/emby/", listener.local_addr().unwrap())).unwrap();
        let session = Session {
            account: Default::default(),
            url_headers: Some((base, HeaderMap::new())),
            server_name_hash: String::new(),
        };
        let source: MediaSource = serde_json::from_value(json!({
            "Id": "version2", "ItemId": "42", "Path": "/media/film.strm"
        }))
        .unwrap();
        let server = tokio::spawn(async move {
            for response in [
                "200 OK\r\n\r\nhttps://cdn.example/a.mp4|Cookie=demo",
                "302 Found\r\nLocation: https://cdn.example/b.mp4\r\n\r\n",
                "403 Forbidden\r\n\r\nnot permitted",
                "200 OK\r\nContent-Length: 65537\r\n\r\nhttps://cdn.example/truncated",
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
                }
                assert!(request.starts_with("GET /emby/Items/42/Download?MediaSourceId=version2 "));
                assert!(request.contains("range: bytes=0-65535"));
                reader
                    .get_mut()
                    .write_all(format!("HTTP/1.1 {response}").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let media = session.read_strm("1", &source).await.unwrap();
        assert_eq!(media.url, "https://cdn.example/a.mp4");
        assert_eq!(media.headers, ["cookie: demo"]);
        assert_eq!(
            session.read_strm("1", &source).await.unwrap().url,
            "https://cdn.example/b.mp4"
        );
        assert!(session.read_strm("1", &source).await.is_none());
        assert!(session.read_strm("1", &source).await.is_none());
        server.await.unwrap();
    }
}
