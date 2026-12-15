//! 纯逻辑：`/api/state` → 界面该显示什么。
//!
//! 和网页的 `render()` 是同一件事的两份实现，文案刻意对齐网页 —— 两个界面对同一
//! 状态说两套话会让人以为其中一个坏了。拆成纯函数是为了能在 `cargo test` 里把每个
//! 分支走一遍；窗口过程里只剩「把 View 画出来」。

use cross_next::jsonlite;

pub use cross_next::media::Mode;

/// 本机快照和远端 `/api/state` 共用的显示字段。
#[derive(Clone, Debug, PartialEq, Default)]
pub struct State {
    pub present: bool,
    pub mode: Mode,
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// 曲目元数据哈希，换歌才变 —— 据此决定要不要重取封面。
    pub art_tag: String,
    /// 秒。已由服务端外推到响应时刻。
    pub position: Option<f64>,
    pub duration: Option<f64>,
    /// 0.0-1.0；`None` 表示 QQ音乐 当前没有音频会话，不是 0。
    pub volume: Option<f64>,
    pub muted: Option<bool>,
}

impl From<cross_next::media::Snapshot> for State {
    fn from(s: cross_next::media::Snapshot) -> Self {
        Self {
            present: s.present,
            mode: s.mode,
            playing: s.playing,
            title: s.title,
            artist: s.artist,
            album: s.album,
            art_tag: s.art_tag,
            position: s.position,
            duration: s.duration,
            volume: s.volume.map(f64::from),
            muted: s.muted,
        }
    }
}

/// 解析 `/api/state` 的响应体。服务端出错时返回的是 `{"error": ...}`，
/// 那种情况给 `Err(错误文本)`。
pub fn parse_state(json: &str) -> Result<State, String> {
    if let Some(e) = jsonlite::string(json, "error") {
        return Err(e);
    }
    let present = jsonlite::field(json, "present").ok_or("服务端返回的状态缺少 present")?;
    let flag = |k| jsonlite::field(json, k).as_deref() == Some("true");
    let text = |k| jsonlite::string(json, k).unwrap_or_default();

    Ok(State {
        present: present == "true",
        mode: match jsonlite::field(json, "mode").as_deref() {
            Some("smtc") => Mode::Smtc,
            Some("mediakey") => Mode::MediaKey,
            _ => Mode::None,
        },
        playing: flag("playing"),
        title: text("title"),
        artist: text("artist"),
        album: text("album"),
        art_tag: text("artTag"),
        position: jsonlite::number(json, "position"),
        duration: jsonlite::number(json, "duration"),
        volume: jsonlite::number(json, "volume"),
        muted: jsonlite::field(json, "muted").and_then(|v| match v.as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }),
    })
}

/// 和服务端的连接状况。
#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    /// 启动后还没拿到第一个回复。
    Connecting,
    Ok(State),
    /// 传输层失败：对端没开、休眠、网络不通。
    Unreachable,
    /// 401：token 对不上。
    Unauthorized,
    /// 其它：服务端报错、返回了意外的状态码。
    Failed(String),
}

/// 播放键画哪个字形。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    Play,
    Pause,
}

/// 界面要画的全部内容。
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub line1: String,
    pub line2: String,
    pub glyph: Glyph,
    /// 三个按钮是否可点。只有远端允许在找不到目标时回退到全局媒体键。
    pub enabled: bool,
    /// 窗口标题，也是任务栏缩略图上方那行字和 Alt-Tab 里的名字。
    pub caption: String,
    /// 封面是否适用。false 时不管手上有没有图都画占位 —— 换到媒体键模式后
    /// 不该还挂着上一首的封面。
    pub art: bool,
}

/// 没有远端地址时直接控制本机。
pub fn view(link: &Link, addr: Option<&str>) -> View {
    let idle = |line1: &str, line2: &str, enabled| View {
        line1: line1.into(),
        line2: line2.into(),
        glyph: Glyph::Play,
        enabled,
        caption: "cross-next".into(),
        art: false,
    };

    let local = addr.is_none();
    let addr = addr.unwrap_or("本机 QQ音乐");
    let s = match link {
        Link::Connecting => return idle("正在连接…", addr, false),
        Link::Unreachable => return idle("连不上服务端", addr, false),
        Link::Unauthorized => return idle("token 无效", "检查 config.json 里的 token", false),
        Link::Failed(e) if local => return idle("无法读取本机 QQ音乐", first_line(e), false),
        Link::Failed(e) => return idle("服务端出错", first_line(e), false),
        Link::Ok(s) => s,
    };

    let glyph = if s.playing { Glyph::Pause } else { Glyph::Play };

    if !s.present {
        if local {
            return idle("未检测到本机 QQ音乐", "打开 QQ音乐 并播放任意歌曲", false);
        }
        return idle("QQ音乐 未在播放", "打开 QQ音乐 并播放任意歌曲", true);
    }

    // mediakey：QQ音乐 没注册 SMTC，读不到任何元数据。按键仍然有效，所以不该
    // 显示成"未连接"，而是说明能力边界。播放状态来自 Core Audio 是否在出声。
    if s.mode == Mode::MediaKey {
        if local {
            return idle("本机 QQ音乐", "没有媒体会话，仅可调音量", false);
        }
        return View {
            glyph,
            ..idle("QQ音乐 正在播放", "此版本不提供曲目信息", true)
        };
    }

    let title = if s.title.is_empty() {
        "未知曲目"
    } else {
        &s.title
    };
    let line2 = [s.artist.as_str(), s.album.as_str()]
        .into_iter()
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let caption = if s.artist.is_empty() {
        title.to_string()
    } else {
        format!("{title} - {}", s.artist)
    };

    View {
        line1: title.into(),
        line2,
        glyph,
        enabled: true,
        caption,
        art: true,
    }
}

/// 进度 0.0-1.0。`elapsed` 是收到这份状态之后过去的秒数 —— 播放中要往前推，
/// 否则一秒一次的轮询之间进度条是静止的。用的是本机的单调时钟差值，不是两台
/// 机器的绝对时间，所以不受时钟偏移影响（同 `read_timeline` 的考虑）。
///
/// `offset` 是尚未衰减完的纠偏量（秒），见 [`correction`]。
pub fn progress(s: &State, elapsed: f64, offset: f64) -> Option<f64> {
    let (pos, dur) = (s.position?, s.duration?);
    if dur <= 0.0 || !s.present || s.mode != Mode::Smtc {
        return None;
    }
    let pos = if s.playing { pos + elapsed } else { pos };
    Some(((pos + offset) / dur).clamp(0.0, 1.0))
}

/// 纠偏量衰减到 0 所用的秒数。和网页的 SMOOTH_MS 对齐。
pub const SMOOTH_SECS: f64 = 0.6;
/// 差值小于这个数才平滑吸收，再大就当成真的跳了（换歌、别处拖了进度）。
const SMOOTH_MAX_GAP: f64 = 1.5;

/// 新快照到来时，本地已显示的位置（秒）减去新位置。
///
/// 新值几乎总比本地外推略小（网络延迟、两边时钟的细微误差），直接覆盖就是
/// 进度条每秒往回抽一下。所以同一首歌、播放中、差得不多时，把差值记下来，
/// 由 [`decay`] 在 `SMOOTH_SECS` 内衰减到 0；其余情况返回 0，即硬跳。
pub fn correction(shown: Option<f64>, old: &State, new: &State) -> f64 {
    let (Some(shown), Some(pos)) = (shown, new.position) else {
        return 0.0;
    };
    let same = old.art_tag == new.art_tag
        && matches!((old.duration, new.duration), (Some(a), Some(b)) if (a - b).abs() < 0.5);
    let gap = shown - pos;
    if same && new.playing && gap.abs() < SMOOTH_MAX_GAP {
        gap
    } else {
        0.0
    }
}

/// `since` 秒之后还剩多少纠偏量，线性衰减。
pub fn decay(corr: f64, since: f64) -> f64 {
    corr * (1.0 - since / SMOOTH_SECS).clamp(0.0, 1.0)
}

/// 本地此刻显示的位置（秒），供下一次 [`correction`] 用。无时间轴时为 `None`。
pub fn shown_secs(s: &State, elapsed: f64, offset: f64) -> Option<f64> {
    let dur = s.duration?;
    progress(s, elapsed, offset).map(|p| p * dur)
}

/// 服务端/客户端的错误文本常带一段换行后的建议，单行显示只要第一行。
fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: Option<&str> = Some("192.168.1.5:8770");

    fn smtc() -> State {
        parse_state(
            r#"{"present":true,"mode":"smtc","matched":true,"playing":true,"aumid":"QQMusic",
            "title":"晴天","artist":"周杰伦","album":"叶惠美","artTag":"abc",
            "position":10.000,"duration":200.000,"canSeek":false,"volume":0.5000,"muted":false}"#,
        )
        .unwrap()
    }

    #[test]
    fn parses_server_state() {
        let s = smtc();
        assert!(s.present && s.playing);
        assert_eq!(s.mode, Mode::Smtc);
        assert_eq!((s.title.as_str(), s.artist.as_str()), ("晴天", "周杰伦"));
        assert_eq!(s.art_tag, "abc");
        assert_eq!(
            (s.position, s.duration, s.volume),
            (Some(10.0), Some(200.0), Some(0.5))
        );
        assert_eq!(s.muted, Some(false));
    }

    #[test]
    fn parses_nulls_as_none() {
        let s = parse_state(
            r#"{"present":false,"mode":"none","playing":false,"title":"","artist":"",
            "album":"","artTag":"","position":null,"duration":null,"volume":null,"muted":null}"#,
        )
        .unwrap();
        assert_eq!(
            (s.position, s.duration, s.volume, s.muted),
            (None, None, None, None)
        );
        assert_eq!(s.mode, Mode::None);
    }

    #[test]
    fn server_error_and_garbage_are_errors() {
        assert_eq!(
            parse_state(r#"{"error":"媒体线程没响应"}"#),
            Err("媒体线程没响应".into())
        );
        assert!(parse_state("<html>").is_err());
    }

    #[test]
    fn titles_with_quotes_survive() {
        let s =
            parse_state(r#"{"present":true,"mode":"smtc","title":"\"Heroes\"","artist":"Bowie"}"#)
                .unwrap();
        assert_eq!(view(&Link::Ok(s), ADDR).caption, "\"Heroes\" - Bowie");
    }

    #[test]
    fn playing_track() {
        let v = view(&Link::Ok(smtc()), ADDR);
        assert_eq!(v.line1, "晴天");
        assert_eq!(v.line2, "周杰伦 · 叶惠美");
        assert_eq!(v.caption, "晴天 - 周杰伦");
        assert_eq!(v.glyph, Glyph::Pause);
        assert!(v.enabled && v.art);
    }

    #[test]
    fn paused_track_shows_play() {
        let s = State {
            playing: false,
            ..smtc()
        };
        assert_eq!(view(&Link::Ok(s), ADDR).glyph, Glyph::Play);
    }

    #[test]
    fn missing_metadata_falls_back() {
        let s = State {
            title: String::new(),
            artist: String::new(),
            ..smtc()
        };
        let v = view(&Link::Ok(s.clone()), ADDR);
        // 只剩专辑时第二行就是专辑，和网页一样。
        assert_eq!((v.line1.as_str(), v.line2.as_str()), ("未知曲目", "叶惠美"));
        assert_eq!(v.caption, "未知曲目");
        let bare = State {
            album: String::new(),
            ..s
        };
        assert_eq!(view(&Link::Ok(bare), ADDR).line2, "");
    }

    #[test]
    fn mediakey_mode_has_no_art_but_works() {
        let s = State {
            mode: Mode::MediaKey,
            playing: true,
            ..State {
                present: true,
                ..Default::default()
            }
        };
        let v = view(&Link::Ok(s), ADDR);
        assert_eq!(v.line1, "QQ音乐 正在播放");
        assert!(v.enabled && !v.art);
        assert_eq!(v.glyph, Glyph::Pause);
    }

    #[test]
    fn absent_player_keeps_buttons_enabled() {
        let v = view(&Link::Ok(State::default()), ADDR);
        assert_eq!(v.line1, "QQ音乐 未在播放");
        assert!(v.enabled && !v.art);
    }

    #[test]
    fn local_snapshot_matches_remote_display() {
        let s = cross_next::media::Snapshot {
            present: true,
            mode: Mode::Smtc,
            playing: true,
            title: "晴天".into(),
            artist: "周杰伦".into(),
            album: "叶惠美".into(),
            art_tag: "abc".into(),
            position: Some(10.0),
            duration: Some(200.0),
            volume: Some(0.5),
            muted: Some(false),
            ..Default::default()
        };
        let local = State::from(s);
        assert_eq!(local, smtc());
        assert_eq!(view(&Link::Ok(local), None), view(&Link::Ok(smtc()), ADDR));
    }

    #[test]
    fn local_never_offers_global_transport() {
        let missing = view(&Link::Ok(State::default()), None);
        assert!(!missing.enabled && !missing.art);
        let audio = view(
            &Link::Ok(State {
                present: true,
                mode: Mode::MediaKey,
                volume: Some(0.5),
                ..Default::default()
            }),
            None,
        );
        assert!(!audio.enabled && !audio.art);
        assert!(audio.line2.contains("音量"));
        assert!(
            view(&Link::Failed("SMTC".into()), None)
                .line1
                .contains("本机")
        );
    }

    #[test]
    fn link_failures_disable_buttons() {
        for (link, line1) in [
            (Link::Connecting, "正在连接…"),
            (Link::Unreachable, "连不上服务端"),
            (Link::Unauthorized, "token 无效"),
            (Link::Failed("媒体线程没响应\n\n详情".into()), "服务端出错"),
        ] {
            let v = view(&link, ADDR);
            assert_eq!(v.line1, line1);
            assert!(!v.enabled && !v.art, "{line1}");
        }
        assert_eq!(view(&Link::Unreachable, ADDR).line2, ADDR.unwrap());
        assert_eq!(view(&Link::Failed("a\nb".into()), ADDR).line2, "a");
    }

    #[test]
    fn progress_extrapolates_only_while_playing() {
        let s = smtc();
        assert_eq!(progress(&s, 0.0, 0.0), Some(0.05));
        assert_eq!(progress(&s, 10.0, 0.0), Some(0.1));
        let paused = State {
            playing: false,
            ..smtc()
        };
        assert_eq!(progress(&paused, 10.0, 0.0), Some(0.05));
        // 外推不越过结尾。
        assert_eq!(progress(&s, 1000.0, 0.0), Some(1.0));
    }

    #[test]
    fn progress_absent_without_timeline() {
        assert_eq!(
            progress(
                &State {
                    duration: None,
                    ..smtc()
                },
                0.0,
                0.0
            ),
            None
        );
        assert_eq!(
            progress(
                &State {
                    duration: Some(0.0),
                    ..smtc()
                },
                0.0,
                0.0
            ),
            None
        );
        assert_eq!(
            progress(
                &State {
                    mode: Mode::MediaKey,
                    ..smtc()
                },
                0.0,
                0.0
            ),
            None
        );
    }

    // 新快照几乎总比本地外推略小。直接覆盖就是进度条每秒往回抽一下。
    #[test]
    fn small_drift_is_absorbed_not_snapped() {
        let old = smtc(); // position 10, duration 200, playing, artTag abc
        let new = State {
            position: Some(10.8),
            ..smtc()
        };
        // 本地已推到 11.0s，新值是 10.8s：差值 0.2 应被记为纠偏。
        let corr = correction(Some(11.0), &old, &new);
        assert!((corr - 0.2).abs() < 1e-9, "corr = {corr}");
        // 刚收到时显示位置不变（11.0s），不往回跳。
        let shown = shown_secs(&new, 0.0, corr).unwrap();
        assert!((shown - 11.0).abs() < 1e-9, "shown = {shown}");
        // 衰减完之后回到服务端的时间线上：10.8 + 0.6 = 11.4s。
        let corr_later = decay(corr, SMOOTH_SECS);
        assert_eq!(corr_later, 0.0);
        let shown_later = shown_secs(&new, SMOOTH_SECS, corr_later).unwrap();
        assert!((shown_later - 11.4).abs() < 1e-9, "shown = {shown_later}");
        // 中途应落在两者之间，而不是瞬间跳过去。
        let mid = shown_secs(&new, 0.3, decay(corr, 0.3)).unwrap();
        assert!(mid > 11.0 && mid < 11.4, "mid = {mid}");
    }

    #[test]
    fn large_gap_and_track_change_snap() {
        let old = smtc();
        // 别处拖了进度：差 20 秒，硬跳。
        let elsewhere = State {
            position: Some(30.0),
            ..smtc()
        };
        assert_eq!(correction(Some(10.0), &old, &elsewhere), 0.0);
        // 换歌：artTag 变了，哪怕差值很小也硬跳。
        let other_track = State {
            position: Some(10.1),
            art_tag: "xyz".into(),
            ..smtc()
        };
        assert_eq!(correction(Some(10.0), &old, &other_track), 0.0);
        // 暂停时不吸收 —— 外推停了，差值意味着真的跳了。
        let paused = State {
            position: Some(10.1),
            playing: false,
            ..smtc()
        };
        assert_eq!(correction(Some(10.0), &old, &paused), 0.0);
        // 没有本地值（刚切到有进度条的界面）也不纠偏。
        assert_eq!(correction(None, &old, &paused), 0.0);
    }
}
