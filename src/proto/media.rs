//! 媒体播放进度上报编码：enc 签名与请求串拼接。

use serde::Deserialize;

use crate::proto::error::ProtoError;

const ENC_SALT: &str = "d_yHJ!$pdA~5";

pub fn enc_source(
    clazz_id: &str,
    user_id: &str,
    job_id: &str,
    object_id: &str,
    playing_secs: u32,
    duration_secs: u32,
) -> String {
    format!(
        "[{clazz_id}][{user_id}][{job_id}][{object_id}][{}][{ENC_SALT}][{}][0_{duration_secs}]",
        u64::from(playing_secs) * 1000,
        u64::from(duration_secs) * 1000,
    )
}

pub fn enc(
    clazz_id: &str,
    user_id: &str,
    job_id: &str,
    object_id: &str,
    playing_secs: u32,
    duration_secs: u32,
) -> String {
    use md5::{Digest, Md5};

    let digest = Md5::digest(
        enc_source(
            clazz_id,
            user_id,
            job_id,
            object_id,
            playing_secs,
            duration_secs,
        )
        .as_bytes(),
    );
    let mut hex = String::with_capacity(32);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[derive(Debug, Clone)]
pub struct Report<'a> {
    pub clazz_id: &'a str,
    pub course_id: &'a str,
    pub job_id: &'a str,
    pub object_id: &'a str,
    pub user_id: &'a str,
    pub playing_secs: u32,
    pub duration_secs: u32,
    pub isdrag: u8,
    pub other_info: &'a str,
}

impl Report<'_> {
    pub fn enc(&self) -> String {
        enc(
            self.clazz_id,
            self.user_id,
            self.job_id,
            self.object_id,
            self.playing_secs,
            self.duration_secs,
        )
    }

    pub fn params(&self, now_ms: u128) -> Vec<(String, String)> {
        self.params_with_dtype(now_ms, "Video")
    }

    pub fn params_with_dtype(&self, now_ms: u128, dtype: &str) -> Vec<(String, String)> {
        self.params_with_options(
            now_ms,
            &ReportOptions {
                dtype,
                ..ReportOptions::default()
            },
        )
    }

    pub fn params_with_options(
        &self,
        now_ms: u128,
        options: &ReportOptions<'_>,
    ) -> Vec<(String, String)> {
        let pair = |key: &str, value: String| (key.to_owned(), value);
        let other_info = self.other_info.split('&').next().unwrap_or_default();
        let mut params = vec![
            pair("clazzId", self.clazz_id.to_owned()),
            pair("playingTime", self.playing_secs.to_string()),
            pair("duration", self.duration_secs.to_string()),
            pair("clipTime", format!("0_{}", self.duration_secs)),
            pair("objectId", self.object_id.to_owned()),
            pair("otherInfo", other_info.to_owned()),
            pair("courseId", self.course_id.to_owned()),
            pair("jobid", self.job_id.to_owned()),
            pair("userid", self.user_id.to_owned()),
            pair("isdrag", self.isdrag.to_string()),
            pair("view", "pc".to_owned()),
            pair("enc", self.enc()),
            pair("rt", options.rt.unwrap_or("0.9").to_owned()),
            pair(
                "videoFaceCaptureEnc",
                options
                    .video_face_capture_enc
                    .unwrap_or_default()
                    .to_owned(),
            ),
            pair("dtype", options.dtype.to_owned()),
            pair("_t", now_ms.to_string()),
        ];
        for (key, value) in [
            ("attDuration", options.att_duration),
            ("attDurationEnc", options.att_duration_enc),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                params.push(pair(key, value.to_owned()));
            }
        }
        params
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ReportOptions<'a> {
    pub dtype: &'a str,
    pub rt: Option<&'a str>,
    pub att_duration: Option<&'a str>,
    pub att_duration_enc: Option<&'a str>,
    pub video_face_capture_enc: Option<&'a str>,
}

impl Default for ReportOptions<'_> {
    fn default() -> Self {
        Self {
            dtype: "Video",
            rt: None,
            att_duration: None,
            att_duration_enc: None,
            video_face_capture_enc: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportStatus {
    pub is_passed: bool,
    pub play_time: Option<u32>,
    pub duration: u32,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(untagged)]
enum BoolOrInt {
    Bool(bool),
    Int(i64),
}

impl BoolOrInt {
    fn is_true(self) -> bool {
        match self {
            Self::Bool(value) => value,
            Self::Int(value) => value != 0,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawReport {
    #[serde(rename = "isPassed", alias = "ispassed", alias = "IsPassed")]
    is_passed: BoolOrInt,
    #[serde(rename = "playTime", alias = "playtime", alias = "PlayTime", default)]
    play_time: Option<u32>,
    #[serde(default)]
    duration: Option<u32>,
}

pub fn parse_report(body: &str, requested_duration: u32) -> Result<ReportStatus, ProtoError> {
    let raw: RawReport = serde_json::from_str(body).map_err(|err| {
        ProtoError::drift(
            "multimedia/log",
            format!("响应不是预期的 JSON（{err}）：{}", head(body, 200)),
        )
    })?;
    Ok(ReportStatus {
        is_passed: raw.is_passed.is_true(),
        play_time: raw.play_time,
        duration: raw.duration.unwrap_or(requested_duration),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaStatus {
    pub dtoken: String,
    pub duration_secs: u32,
    pub status: String,
}

pub fn parse_media_status(body: &str) -> Result<MediaStatus, ProtoError> {
    #[derive(Deserialize)]
    struct Raw {
        #[serde(default)]
        dtoken: String,
        #[serde(default)]
        duration: u32,
        #[serde(default)]
        status: String,
    }
    let raw: Raw = serde_json::from_str(body).map_err(|err| {
        ProtoError::drift(
            "ananas/status",
            format!("响应不是预期的 JSON（{err}）：{}", head(body, 200)),
        )
    })?;
    if raw.dtoken.is_empty() {
        return Err(ProtoError::drift(
            "ananas/status",
            format!("缺 dtoken：{}", head(body, 200)),
        ));
    }
    Ok(MediaStatus {
        dtoken: raw.dtoken,
        duration_secs: raw.duration,
        status: raw.status,
    })
}

fn head(body: &str, limit: usize) -> String {
    let text: String = body.chars().take(limit).collect();
    let text = text.trim();
    if text.is_empty() {
        "<空响应>".to_owned()
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample_report() -> Report<'static> {
        Report {
            clazz_id: "300000002",
            course_id: "300000001",
            job_id: "1700000000000001",
            object_id: "a0b1c2d3e4f5061728394a5b6c7d8e9f",
            // 真实 uid：enc 向量要对得上服务端原文，不能替换；勿再复制到 fixture、文档或日志。
            user_id: "100000001",
            playing_secs: 58,
            duration_secs: 2901,
            isdrag: 3,
            other_info: "nodeId_1-cpi_100000002&courseId=300000001",
        }
    }
    fn value<'a>(params: &'a [(String, String)], key: &str) -> &'a str {
        params
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_default()
    }
    #[test]
    fn report_parses_bool_numeric_aliases_and_reports_edges() {
        let status = |is_passed, play_time, duration| ReportStatus {
            is_passed,
            play_time,
            duration,
        };
        assert_eq!(
            parse_report(r#"{"isPassed":true,"playTime":58,"duration":2901}"#, 750).unwrap(),
            status(true, Some(58), 2901)
        );
        assert_eq!(
            parse_report(r#"{"isPassed":0,"playTime":0,"duration":750}"#, 999).unwrap(),
            status(false, Some(0), 750)
        );
        // 层里发过的两种别名拼写都要认，缺 duration 时回落到请求里的时长。
        let alias_form = r#"{"ispassed":1,"playtime":30}"#;
        assert_eq!(
            parse_report(alias_form, 750).unwrap(),
            status(true, Some(30), 750)
        );
        // 2026-12-07 真账号实测正文（tests/fixtures/multimedia_log/ 同名文件）。
        let body = r#"{"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}"#;
        assert_eq!(parse_report(body, 2901).unwrap(), status(false, None, 2901));
        let err = parse_report(r#"{"playTime":30,"duration":750}"#, 750).unwrap_err();
        assert!(matches!(
            err,
            ProtoError::ParseDrift {
                endpoint: "multimedia/log",
                ..
            }
        ));
    }
    #[test]
    fn media_status_requires_dtoken() {
        let status =
            parse_media_status(r#"{"status":"success","dtoken":"4a4a57","duration":750}"#).unwrap();
        assert_eq!(
            (
                status.dtoken.as_str(),
                status.duration_secs,
                status.status.as_str()
            ),
            ("4a4a57", 750, "success")
        );
        assert!(matches!(
            parse_media_status(r#"{"status":"success","duration":750}"#),
            Err(ProtoError::ParseDrift { .. })
        ));
        assert!(matches!(
            parse_media_status("<html>403</html>"),
            Err(ProtoError::ParseDrift { .. })
        ));
    }
    #[test]
    fn report_options_append_only_present_optional_fields_and_override_rt() {
        let report = Report {
            clazz_id: "1122334",
            course_id: "23456789",
            job_id: "9001",
            playing_secs: 30,
            duration_secs: 60,
            other_info: "nodeId_1-cpi_100000002-rt_1&courseId=23456789",
            ..sample_report()
        };
        let base = report.params_with_dtype(1_700_000_000_000, "Audio");
        assert_eq!(base.len(), 16);
        assert_eq!(
            (
                value(&base, "rt"),
                value(&base, "videoFaceCaptureEnc"),
                value(&base, "dtype")
            ),
            ("0.9", "", "Audio")
        );
        let full = report.params_with_options(
            1_700_000_000_000,
            &ReportOptions {
                dtype: "Video",
                rt: Some("1"),
                att_duration: Some("60"),
                att_duration_enc: Some("att-enc"),
                video_face_capture_enc: Some("face-enc"),
            },
        );
        assert_eq!(full.len(), 18);
        for (key, expected) in [
            ("rt", "1"),
            ("videoFaceCaptureEnc", "face-enc"),
            ("attDuration", "60"),
            ("attDurationEnc", "att-enc"),
            ("playingTime", "30"),
            ("dtype", "Video"),
        ] {
            assert_eq!(value(&full, key), expected, "{key}");
        }
        let empty_optional = report.params_with_options(
            1_700_000_000_000,
            &ReportOptions {
                dtype: "Video",
                rt: Some("0.9"),
                att_duration: Some(""),
                att_duration_enc: None,
                video_face_capture_enc: None,
            },
        );
        assert_eq!(empty_optional.len(), 16);
    }
}
