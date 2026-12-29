use std::fmt::Write;

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
};

use super::{ApiError, App, File, Options, Result, Session, encode, service, subtitles};

const MIME: &str = "application/vnd.apple.mpegurl; charset=utf-8";
const CAPTION_WINDOW: u32 = 60;

fn quote(value: &str) -> String {
    value.replace(['"', '\r', '\n', '\\'], " ")
}

fn caption(out: &mut String, id: &str, track: &str, title: &str, lang: &str) {
    let lang = if lang.is_empty() { "und" } else { lang };
    let name = if title.trim().is_empty() { lang } else { title };
    let _ = writeln!(
        out,
        r#"#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="{} ({track})",LANGUAGE="{}",DEFAULT=NO,AUTOSELECT=YES,FORCED=NO,URI="/gst/{id}/subs/{track}.m3u8""#,
        quote(name),
        quote(lang),
    );
}

fn render(text: String) -> Response {
    (
        [("content-type", MIME), ("cache-control", "no-store")],
        text,
    )
        .into_response()
}

pub async fn master(
    State(app): State<App>,
    axum::Extension(access): axum::Extension<crate::http::security::Access>,
    player: Option<axum::Extension<super::handoff::Source>>,
    Path(hash): Path<String>,
    Query(query): Query<Options>,
) -> Result<Response> {
    let session = service(&app)?.open(&app, &hash, &query, access).await?;
    if let Some(axum::Extension(source)) = player {
        source.select(&app, &session.active.hash, Some(session.file.id));
    }
    let id = &session.id;
    let mut list = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    let mut has_subtitles = false;
    if session.config.subtitles {
        for track in session.info.subtitles() {
            caption(
                &mut list,
                id,
                &track.index.to_string(),
                &track.title,
                &track.language,
            );
            has_subtitles = true;
        }
        let meta = session.active.metadata().await.map_err(ApiError::timeout)?;
        for track in subtitles::tracks(&hash, &session.file, &meta.files)
            .into_iter()
            .take(64)
        {
            caption(
                &mut list,
                id,
                &format!("ext-{}", track.index),
                &track.title,
                track.lang,
            );
            has_subtitles = true;
        }
    }
    let bandwidth = u64::from(session.config.video_bitrate + session.config.audio_bitrate) * 1250;
    if session.boundaries().is_some() {
        // A passthrough stream is not constrained by the encoder bitrate.
        // Estimate from container size and duration, with 25% headroom.
        let info = &session.info;
        let rate =
            u128::from(info.file_size) * 10_000_000_000 / u128::from(info.duration_ns.max(1));
        let _ = write!(list, "#EXT-X-STREAM-INF:BANDWIDTH={}", rate.max(1));
        let video = info.video();
        if video.width > 0 && video.height > 0 {
            let _ = write!(list, ",RESOLUTION={}x{}", video.width, video.height);
        }
    } else {
        let _ = write!(list, "#EXT-X-STREAM-INF:BANDWIDTH={bandwidth}");
    }
    if has_subtitles {
        list.push_str(",SUBTITLES=\"subs\"");
    }
    let _ = write!(list, "\n/gst/{id}/video.m3u8?audio={}", session.audio);
    if query.seconds > 0 {
        let _ = write!(list, "&seconds={}", query.seconds);
    }
    list.push('\n');
    let mut response = render(list);
    if let Some(plan) = &session.native {
        response.headers_mut().insert(
            "x-crabserver-video",
            axum::http::HeaderValue::from_static(plan.description()),
        );
        if let Some(mode) = plan.tone_mapping() {
            response.headers_mut().insert(
                "x-crabserver-tone-map",
                axum::http::HeaderValue::from_static(mode),
            );
        }
    }
    Ok(response)
}

pub async fn video(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<Options>,
) -> Result<Response> {
    let session = service(&app)?.lookup(&id)?;
    let (seconds, index) = if let Some(bounds) = session.boundaries() {
        let longest = bounds
            .windows(2)
            .map(|w| w[1] - w[0])
            .max()
            .unwrap_or_default();
        let position = u64::from(query.seconds) * 1_000_000_000;
        let index = bounds
            .partition_point(|time| *time <= position)
            .saturating_sub(1);
        (longest.div_ceil(1_000_000_000) as u32, index as u32)
    } else {
        let seconds = session.config.segment_seconds;
        (seconds, query.seconds / seconds)
    };
    let start = index.min(session.count().saturating_sub(1));
    let audio = session.audio;
    let transport = session.transport_stream();
    let mut list = format!(
        "#EXTM3U\n#EXT-X-VERSION:{}\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:{seconds}\n\
         #EXT-X-MEDIA-SEQUENCE:{start}\n#EXT-X-INDEPENDENT-SEGMENTS\n",
        if transport { 6 } else { 7 }
    );
    if !transport {
        // The first fragment also produces the MP4 initialization data. When
        // resuming a VOD, do not download and transcode the beginning first.
        let mut init = format!("/gst/{id}/init.mp4?audio={audio}");
        if start > 0 {
            let _ = write!(init, "&segment={start}");
        }
        let _ = writeln!(list, "#EXT-X-MAP:URI=\"{init}\"");
    }
    let kind = if transport { "ts" } else { "m4s" };
    for n in start..session.count() {
        let _ = writeln!(
            list,
            "#EXTINF:{:.6},\n/gst/{id}/seg/{n}.{kind}?audio={audio}",
            session.seconds(n)
        );
    }
    list.push_str("#EXT-X-ENDLIST\n");
    Ok(render(list))
}

async fn external(session: &Session, index: usize) -> Result<(File, String)> {
    let meta = session.active.metadata().await.map_err(ApiError::timeout)?;
    let track = subtitles::tracks(&session.active.hash, &session.file, &meta.files)
        .into_iter()
        .find(|track| track.index == index)
        .ok_or_else(ApiError::missing)?;
    let file = meta.file(index).ok_or_else(ApiError::missing)?;
    Ok((file.clone(), track.format))
}

fn timestamp_map(text: &str, origin: u64) -> String {
    let (header, cues) = text.split_once("\n\n").unwrap_or((text, ""));
    let mut output = String::with_capacity(text.len() + 64);
    for line in header.lines() {
        if !line.starts_with("X-TIMESTAMP-MAP=") {
            let _ = writeln!(output, "{line}");
        }
    }
    let _ = writeln!(
        output,
        "X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:{origin}\n"
    );
    output.push_str(cues);
    output
}

fn webvtt(session: &Session, data: Bytes) -> Result<Response> {
    let origin = session
        .native
        .as_ref()
        .map_or(0, |plan| plan.subtitle_origin());
    let data = if origin > 0 {
        let text = std::str::from_utf8(&data).map_err(ApiError::bad)?;
        Bytes::from(timestamp_map(text, origin))
    } else {
        data
    };
    Ok(([("content-type", "text/vtt; charset=utf-8")], data).into_response())
}

pub async fn captions(
    State(app): State<App>,
    Path((id, name)): Path<(String, String)>,
) -> Result<Response> {
    let session = service(&app)?.lookup(&id)?;
    if !session.config.subtitles {
        return Err(ApiError::missing());
    }
    if let Some(track) = name.strip_suffix(".m3u8") {
        let duration = session.duration();
        let mut list = String::from(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MEDIA-SEQUENCE:0\n",
        );
        if let Some(ext) = track
            .strip_prefix("ext-")
            .and_then(|n| n.parse::<usize>().ok())
        {
            external(&session, ext).await?;
            let _ = writeln!(
                list,
                "#EXT-X-TARGETDURATION:{}\n#EXTINF:{duration:.6},\n/gst/{id}/subs/ext-{ext}.vtt",
                duration.ceil()
            );
        } else {
            let index = track.parse::<usize>().map_err(ApiError::bad)?;
            if !session.info.subtitles().any(|t| t.index == index) {
                return Err(ApiError::missing());
            }
            let _ = writeln!(list, "#EXT-X-TARGETDURATION:{CAPTION_WINDOW}");
            for start in (0..duration.ceil() as u32).step_by(CAPTION_WINDOW as usize) {
                let length = (duration - f64::from(start)).min(f64::from(CAPTION_WINDOW));
                let _ = writeln!(
                    list,
                    "#EXTINF:{length:.6},\n/gst/{id}/subs/{index}-{start}.vtt"
                );
            }
        }
        list.push_str("#EXT-X-ENDLIST\n");
        return Ok(render(list));
    }
    let (track, number) = name
        .strip_suffix(".vtt")
        .and_then(|name| name.split_once('-'))
        .ok_or_else(ApiError::missing)?;
    if track == "ext" {
        let index = number.parse::<usize>().map_err(ApiError::bad)?;
        let (file, format) = external(&session, index).await?;
        let text = subtitles::read_text(&app, &session.active, &file).await?;
        let data = subtitles::to_vtt(&text, &format)?;
        return webvtt(&session, Bytes::from(data));
    }
    let index = track.parse::<usize>().map_err(ApiError::bad)?;
    let start = number.parse::<u32>().map_err(ApiError::bad)?;
    if !session.info.subtitles().any(|t| t.index == index)
        || !start.is_multiple_of(CAPTION_WINDOW)
        || f64::from(start) >= session.duration()
    {
        return Err(ApiError::missing());
    }
    let data = encode::captions(&app, &session, index, start, CAPTION_WINDOW).await?;
    webvtt(&session, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webvtt_replaces_only_the_header_mapping() {
        let input = concat!(
            "WEBVTT Example\n",
            "X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:0\n\n",
            "00:01.000 --> 00:02.000\nX-TIMESTAMP-MAP=cue\n",
        );
        let mapped = timestamp_map(input, 324_090_000);
        assert!(mapped.starts_with(
            "WEBVTT Example\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:324090000\n\n"
        ));
        assert!(mapped.ends_with("00:01.000 --> 00:02.000\nX-TIMESTAMP-MAP=cue\n"));
        assert_eq!(timestamp_map(&mapped, 324_090_000), mapped);
    }
}
