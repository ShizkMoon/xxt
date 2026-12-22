//! 视频/音频进度上报：参数拼接、enc 计算、响应解析。
//!
//! 出处：REDESIGN §2（Samueli924/chaoxing `api/base.py` 原文，hyskr 同式）。
//! 这一层只做纯计算与解析，不发请求——URL 前缀的两种形态在 `endpoints` 里，
//! 发请求与开关由根 package 的 `brush probe` 决定（M1 spike，roadmap §3）。
//!
//! 协议事实（2026-12-07 实跳复核，docs/design/m1-spike.md）：
//! 请求是 GET，响应是 JSON，`isPassed` 是布尔，`playTime`/`duration` 单位秒。

use serde::Deserialize;

use crate::proto::error::ProtoError;

/// enc 的拼接盐。照抄生态原文，不是本仓库自造；改它服务端必判校验失败。
const ENC_SALT: &str = "d_yHJ!$pdA~5";

/// enc 的明文串（REDESIGN §2）：
/// `[{clazzId}][{userid}][{jobid}][{objectId}][{playingTime*1000}][salt][{duration*1000}][0_{duration}]`。
///
/// 单独公开是为了让拼接顺序有可断言的形状：enc 是 md5，任何顺序错误在测试里
/// 都只会表现为「哈希不相等」，看不出错在哪一段。测试同时锁 `enc_source` 的字面量与 `enc` 的哈希。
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

/// 上报参数的 `enc` 字段：`enc_source` 的 md5，32 位小写 hex。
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

/// 一次上报的全部入参。`other_info` 原样取自任务卡（卡上带 nodeId/cpi/rt/ds/ff 等片段，
/// 自己拼出来的串与页面不一致时服务端会把它当作另一条播放记录）。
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

    /// 查询串。顺序照抄播放器的拼接（`ananas/videojs-ext/videojs-ext.min.js`：
    /// `reportUrl + '/' + dtoken + '?clazzId=' + ... `），`_t` 是毫秒时间戳。
    ///
    /// 两处看起来多余、但实测决定 200 还是 403 的细节：
    /// - `videoFaceCaptureEnc` 即使为空也必须出现。缺它时 `multimedia/log` 一律回
    ///   403 的「9011 没有权限」页（2026-12-07 六次实测，见 docs/design/m1-spike.md）。
    /// - `otherInfo` 只发到第一个 `&`。播放器不编码、直接拼进查询串，卡上的
    ///   `&courseId=...` 因此是**另一个参数**；courseId 由这里单独给出。
    pub fn params(&self, now_ms: u128) -> Vec<(String, String)> {
        self.params_with_dtype(now_ms, "Video")
    }

    /// 同 [`Report::params`]，但 `dtype` 可换（音频链的 `dtype` 证据见
    /// `chaoxing/api/base.py:699` 与 `main.py:284`：音频发 `Audio`）。
    /// 参数顺序与 16 个键保持不变。
    pub fn params_with_dtype(&self, now_ms: u128, dtype: &str) -> Vec<(String, String)> {
        self.params_with_options(
            now_ms,
            &ReportOptions {
                dtype,
                ..ReportOptions::default()
            },
        )
    }

    /// 带卡片可选上报参数的完整形态。基础 16 键及其顺序固定；`attDuration` /
    /// `attDurationEnc` 只在卡片有真值时追加（`base.py:713-717`），`rt` 可由调用方
    /// 按卡片 `property.rt` / `otherInfo -rt_d|-rt_1` 传入，缺省保持 `0.9`。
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

/// 卡片透传给媒体上报的可选字段；默认值与既有 16 参数协议一致。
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

/// 上报响应的三个量。其余字段（`msg`、`dtoken` 回显等）不进结构体：协议层只承诺
/// 这三个有测试与 fixture 锁住，多取的字段没有 parser 就是没有证据。
///
/// `play_time` 可为空：2026-12-07 实测，一次 200 的正文只有
/// `{"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}`，服务端不回显进度。
/// 调用方缺省用自己上报的秒数，`is_passed` 仍然必须出现。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportStatus {
    pub is_passed: bool,
    pub play_time: Option<u32>,
    pub duration: u32,
}

/// `isPassed` 的两形态：布尔或 0/1（D7）。服务端两种都发过，fixture 各锁一份。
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

/// 解析上报响应。缺 `isPassed` 一律 ParseDrift 并带正文前 200 字：静默取默认值会把
/// 「端点改版」伪装成「未通过」，正是 D1 要消灭的那类 bug。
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

/// `ananas/status` 的响应：上报 URL 里的 `dtoken` 与总时长都从这里来。
/// `status != "success"` 表示媒体没转码好或权限不足，调用方必须停手。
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

    #[test]
    fn report_parses_bool_and_numeric_is_passed() {
        let bool_form = r#"{"isPassed":true,"playTime":58,"duration":2901}"#;
        assert_eq!(
            parse_report(bool_form, 750).unwrap(),
            ReportStatus {
                is_passed: true,
                play_time: Some(58),
                duration: 2901,
            }
        );
        let zero_form = r#"{"isPassed":0,"playTime":0,"duration":750}"#;
        assert_eq!(
            parse_report(zero_form, 999).unwrap(),
            ReportStatus {
                is_passed: false,
                play_time: Some(0),
                duration: 750,
            }
        );
        // 层里发过的两种别名拼写都要认，缺 duration 时回落到请求里的时长。
        let alias_form = r#"{"ispassed":1,"playtime":30}"#;
        assert_eq!(
            parse_report(alias_form, 750).unwrap(),
            ReportStatus {
                is_passed: true,
                play_time: Some(30),
                duration: 750,
            }
        );
    }

    #[test]
    fn report_without_play_time_keeps_the_verdict_and_leaves_progress_unknown() {
        // 2026-12-07 真账号实测正文（tests/fixtures/multimedia_log/ 同名文件）。
        let body = r#"{"isPassed":false,"videoTimeLimit":false,"hasJobLimit":false}"#;
        assert_eq!(
            parse_report(body, 2901).unwrap(),
            ReportStatus {
                is_passed: false,
                play_time: None,
                duration: 2901,
            }
        );
    }

    #[test]
    fn report_without_is_passed_is_a_parse_drift() {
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
        assert_eq!(status.dtoken, "4a4a57");
        assert_eq!(status.duration_secs, 750);
        assert_eq!(status.status, "success");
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
    fn report_params_keep_the_player_order() {
        let report = Report {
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
        };
        let params = report.params(1_700_000_000_000);
        let keys: Vec<&str> = params.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "clazzId",
                "playingTime",
                "duration",
                "clipTime",
                "objectId",
                "otherInfo",
                "courseId",
                "jobid",
                "userid",
                "isdrag",
                "view",
                "enc",
                "rt",
                "videoFaceCaptureEnc",
                "dtype",
                "_t"
            ]
        );
        assert_eq!(params[3].1, "0_2901");
        assert_eq!(params[9].1, "3");
        assert_eq!(params[11].1, report.enc());
        // 空值也要在：服务端把「没有 videoFaceCaptureEnc 参数」当成伪造请求。
        assert_eq!(params[13].1, "");
        assert_eq!(params[15].1, "1700000000000");
    }

    #[test]
    fn other_info_is_cut_at_the_course_id_fragment() {
        let report = Report {
            clazz_id: "300000002",
            course_id: "300000001",
            job_id: "1700000000000001",
            object_id: "a0b1c2d3e4f5061728394a5b6c7d8e9f",
            // 同上：真实 uid 字面量，只在这里存在，不再向外扩散。
            user_id: "100000001",
            playing_secs: 58,
            duration_secs: 2901,
            isdrag: 3,
            other_info: "nodeId_1-cpi_100000002-enc_abc&courseId=300000001",
        };
        let params = report.params(1_700_000_000_000);
        let value = |key: &str| {
            params
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
                .unwrap_or_default()
        };
        assert_eq!(value("otherInfo"), "nodeId_1-cpi_100000002-enc_abc");
        assert_eq!(value("courseId"), "300000001");
    }

    #[test]
    fn report_options_append_only_present_optional_fields_and_override_rt() {
        let report = Report {
            clazz_id: "1122334",
            course_id: "23456789",
            job_id: "9001",
            object_id: "a0b1c2d3e4f5061728394a5b6c7d8e9f",
            user_id: "100000001",
            playing_secs: 30,
            duration_secs: 60,
            isdrag: 3,
            other_info: "nodeId_1-cpi_100000002-rt_1&courseId=23456789",
        };
        let base = report.params_with_dtype(1_700_000_000_000, "Audio");
        assert_eq!(base.len(), 16);
        assert_eq!(base[12].1, "0.9", "缺省 rt");
        assert_eq!(base[13].1, "", "videoFaceCaptureEnc 空值也发");
        assert_eq!(base[14].1, "Audio");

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
        let value = |name: &str| {
            full.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
                .unwrap_or_default()
        };
        assert_eq!(full.len(), 18);
        assert_eq!(value("rt"), "1");
        assert_eq!(value("videoFaceCaptureEnc"), "face-enc");
        assert_eq!(value("attDuration"), "60");
        assert_eq!(value("attDurationEnc"), "att-enc");
        assert_eq!(value("playingTime"), "30");
        assert_eq!(value("dtype"), "Video");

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
