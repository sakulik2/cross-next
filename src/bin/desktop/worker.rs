//! 工作线程：发命令、轮询状态、拉封面。UI 线程不等待网络或媒体会话。
//!
//! 客户端超时是 2 秒，服务端一断，任何一次请求都可能卡满这么久。放在消息循环里
//! 就是窗口拖不动、按钮按不下。所以全部收到这一个线程，结果攒进收件箱，再
//! `PostMessage` 通知 UI 线程来取。
//!
//! 只开一个线程，命令和轮询串行：局域网上一次往返几毫秒，命令最多等一个轮询的
//! 时间；换来的是没有任何并发问题 —— 封面状态、退避计数都只在这里读写。

use crate::model::{self, Link, Mode};
use crate::pixels::{self, Image, Rgb};
use crate::{decode, settings};
use cross_next::client::{self, Config};
use cross_next::media::{self, Command, Reply, Transport};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// UI 线程收到它就去收件箱取事件。
pub const WM_APP_EVENTS: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

/// 正常轮询间隔。与网页一致。
const POLL: Duration = Duration::from_secs(1);
/// 连不上时的退避。服务端那台在休眠时没必要一秒敲一次门，但也别等太久 ——
/// 它醒来后界面该很快恢复。
const BACKOFF: [u64; 5] = [1, 2, 3, 5, 5];
/// 换歌后核对封面的时间点。SMTC 的缩略图有时比曲目元数据慢一拍，换歌瞬间取到的
/// 可能还是上一首的图，所以过一会儿再取几次；内容哈希没变就什么都不做。同网页。
const ART_CHECKS: [u64; 4] = [0, 200, 1200, 3000];
/// 切歌后补几次轮询，让新曲名尽快出来，别等下一个周期。同网页。
const AFTER_SKIP: [u64; 3] = [200, 600, 1400];
/// 封面解码后长边的上限。小组件在 200% 缩放下画 152 像素，任务栏缩略图更大一些。
const ART_MAX: u32 = 400;

pub enum Cmd {
    Transport(Transport),
    /// 相对音量，百分点。
    Volume(i32),
    Mute,
}

pub struct Cover {
    /// 方形，预乘 BGRA。
    pub img: Image,
    /// `(光晕, 底色)`，取不出时 `None`。
    pub colors: Option<(Rgb, Rgb)>,
}

pub enum Event {
    RemoteConfig(Config),
    Link(Link),
    /// 封面换了。`None` 表示现在没有封面。
    Cover(Option<Arc<Cover>>),
    /// 一次性的提示（命令失败之类），在界面上闪一下。
    Notice(String),
}

pub type Inbox = Arc<Mutex<Vec<Event>>>;

/// 每次切换都换一对通道。旧请求可能还在等网络超时，不能阻塞新目标或回写旧封面。
pub fn spawn(hwnd: HWND, remote: Option<Config>) -> (Sender<Cmd>, Inbox) {
    let (tx, rx) = channel();
    let inbox: Inbox = Arc::default();
    let out = Outbox {
        // HWND 不是 Send，跨线程传句柄值本身。
        hwnd: hwnd.0 as isize,
        inbox: Arc::downgrade(&inbox),
    };
    std::thread::Builder::new()
        .name("desktop-worker".into())
        .spawn(move || {
            let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
            run(rx, remote, out);
            if initialized {
                unsafe { CoUninitialize() };
            }
        })
        .expect("起工作线程失败");
    (tx, inbox)
}

struct Outbox {
    hwnd: isize,
    inbox: Weak<Mutex<Vec<Event>>>,
}

impl Outbox {
    fn send(&self, e: Event) {
        let Some(inbox) = self.inbox.upgrade() else {
            return;
        };
        inbox.lock().unwrap().push(e);
        let hwnd = HWND(self.hwnd as *mut _);
        let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_EVENTS, WPARAM(0), LPARAM(0)) };
    }
}

/// 封面这一侧的状态。
#[derive(Default)]
struct Art {
    /// 上次看到的 artTag。`None` 表示当前不适用封面。
    tag: Option<String>,
    /// 当前显示的那张图的内容哈希。`None` 表示当前没有图。
    shown: Option<u64>,
    /// 待做的核对。
    checks: Vec<Instant>,
}

fn run(rx: Receiver<Cmd>, mut remote: Option<Config>, out: Outbox) {
    let mut stamp = config_stamp();
    let mut next_poll = Instant::now();
    let mut extra_polls: Vec<Instant> = Vec::new();
    let mut failures = 0usize;
    let mut art = Art::default();

    loop {
        let now = Instant::now();
        let deadline = art
            .checks
            .iter()
            .chain(&extra_polls)
            .copied()
            .fold(next_poll, Instant::min);

        match rx.recv_timeout(deadline.saturating_duration_since(now)) {
            Ok(first) => {
                let mut skipped = false;
                for cmd in coalesce(first, &rx) {
                    if out.inbox.strong_count() == 0 {
                        return;
                    }
                    skipped |= matches!(cmd, Cmd::Transport(Transport::Next | Transport::Prev));
                    if let Err(e) = execute(remote.as_ref(), &cmd) {
                        out.send(Event::Notice(e.lines().next().unwrap_or("").to_string()));
                    }
                }
                // 命令之后立刻刷新一次，界面别等下一个周期。
                next_poll = Instant::now();
                if skipped {
                    let t = Instant::now();
                    extra_polls = AFTER_SKIP
                        .iter()
                        .map(|ms| t + Duration::from_millis(*ms))
                        .collect();
                }
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {}
            // UI 线程退出了，通道随之关闭。
            Err(RecvTimeoutError::Disconnected) => return,
        }

        let now = Instant::now();
        let poll_due = now >= next_poll || extra_polls.iter().any(|t| *t <= now);
        extra_polls.retain(|t| *t > now);

        if poll_due {
            // config.json 改了就换配置 —— 填错 token 后改文件，界面自己恢复，
            // 不用重启。读坏了就继续用旧的。
            if let Some(cur) = &mut remote {
                let s = config_stamp();
                if s != stamp {
                    stamp = s;
                    if let Some(c) = settings::remote_config()
                        && *cur != c
                    {
                        *cur = c.clone();
                        out.send(Event::RemoteConfig(c));
                        art = Art::default();
                        out.send(Event::Cover(None));
                    }
                }
            }

            let link = poll(remote.as_ref());
            failures = match link {
                Link::Unreachable => failures + 1,
                _ => 0,
            };
            next_poll = now
                + match failures {
                    0 => POLL,
                    n => Duration::from_secs(BACKOFF[(n - 1).min(BACKOFF.len() - 1)]),
                };

            if let Link::Ok(s) = &link {
                track_art(&mut art, s, now, &out);
            }
            out.send(Event::Link(link));
        }

        if out.inbox.strong_count() == 0 {
            return;
        }
        if art.checks.iter().any(|t| *t <= now) {
            art.checks.retain(|t| *t > now);
            fetch_art(remote.as_ref(), &mut art, &out);
        }
    }
}

/// 把排队的命令取空，相邻的音量调整合并成一次。
///
/// 按住音量组合键时键盘自动重复每秒二三十次，而每次音量调整要先读再写两个往返。
/// 不合并的话队列越积越长，松手后音量还在一格一格地走。
fn coalesce(first: Cmd, rx: &Receiver<Cmd>) -> Vec<Cmd> {
    let mut out = vec![first];
    while let Ok(cmd) = rx.try_recv() {
        if let (Some(Cmd::Volume(acc)), Cmd::Volume(d)) = (out.last_mut(), &cmd) {
            *acc += d;
            continue;
        }
        out.push(cmd);
    }
    out
}

fn local_state() -> Result<media::Snapshot, String> {
    match media::desktop().call(Command::Snapshot)? {
        Reply::Snapshot(s) => Ok(s),
        Reply::Error(e) => Err(e),
        _ => Err("本机媒体状态不可用".into()),
    }
}

fn execute_local(cmd: &Cmd) -> Result<(), String> {
    let unavailable = "QQ音乐 当前没有音频会话";
    let command = match cmd {
        Cmd::Transport(Transport::Prev) => Command::Prev,
        Cmd::Transport(Transport::Next) => Command::Next,
        Cmd::Transport(Transport::Toggle) => Command::TogglePlayPause,
        Cmd::Volume(0) => return Ok(()),
        Cmd::Volume(delta) => {
            Command::SetVolume(local_state()?.volume.ok_or(unavailable)? + *delta as f32 / 100.0)
        }
        Cmd::Mute => Command::SetMute(!local_state()?.muted.ok_or(unavailable)?),
    };
    match media::desktop().call(command)? {
        Reply::Accepted(true) => Ok(()),
        Reply::Error(e) => Err(e),
        _ => Err("QQ音乐 未接受这个操作".into()),
    }
}

fn action_name(action: Transport) -> &'static str {
    match action {
        Transport::Next => "next",
        Transport::Prev => "prev",
        Transport::Toggle => "playpause",
    }
}

fn execute(remote: Option<&Config>, cmd: &Cmd) -> Result<(), String> {
    let Some(cfg) = remote else {
        return execute_local(cmd);
    };
    let args: Vec<String> = match cmd {
        Cmd::Transport(a) => vec![action_name(*a).into()],
        Cmd::Volume(0) => return Ok(()),
        Cmd::Volume(d) => vec!["vol".into(), format!("{d:+}")],
        Cmd::Mute => vec!["mute".into()],
    };
    client::dispatch(cfg, &args)
}

fn poll(remote: Option<&Config>) -> Link {
    let Some(cfg) = remote else {
        return match local_state() {
            Ok(s) => Link::Ok(s.into()),
            Err(e) => Link::Failed(e),
        };
    };
    match client::fetch(cfg, "GET", "/api/state", None) {
        Err(_) => Link::Unreachable,
        Ok((401, _)) => Link::Unauthorized,
        Ok((200, body)) => match model::parse_state(&String::from_utf8_lossy(&body)) {
            Ok(s) => Link::Ok(s),
            Err(e) => Link::Failed(e),
        },
        Ok((code, _)) => Link::Failed(format!("服务端返回 HTTP {code}")),
    }
}

/// 根据新状态决定要不要（重新）取封面。
fn track_art(art: &mut Art, s: &model::State, now: Instant, out: &Outbox) {
    let applies = s.present && s.mode == Mode::Smtc;
    if !applies {
        art.tag = None;
        art.checks.clear();
        if art.shown.take().is_some() {
            out.send(Event::Cover(None));
        }
        return;
    }
    if art.tag.as_deref() != Some(s.art_tag.as_str()) {
        art.tag = Some(s.art_tag.clone());
        art.checks = ART_CHECKS
            .iter()
            .map(|ms| now + Duration::from_millis(*ms))
            .collect();
    }
}

fn fetch_art(remote: Option<&Config>, art: &mut Art, out: &Outbox) {
    let bytes = match remote {
        None => match media::desktop().call(Command::Thumbnail) {
            Ok(Reply::Thumbnail(image)) => image.map(|(_, bytes)| bytes),
            _ => return,
        },
        Some(cfg) => match client::fetch(cfg, "GET", "/api/thumbnail", None) {
            Ok((200, b)) if !b.is_empty() => Some(b),
            // 404 = 这首没有封面。
            Ok(_) => None,
            // 传输失败：这次核对作废，不改变现状。
            Err(_) => return,
        },
    };

    let hash = bytes.as_deref().map(fnv);
    if hash == art.shown {
        return;
    }

    let cover = bytes.and_then(|b| decode::decode(&b, ART_MAX)).map(|img| {
        let img = img.crop_square();
        let colors = pixels::pick_colors(&img);
        Arc::new(Cover { img, colors })
    });
    // 解不出来的图按「没有封面」处理，但照样记下哈希，免得每次核对都重解一遍。
    art.shown = hash;
    out.send(Event::Cover(cover));
}

/// FNV-1a，判断两张封面字节是否相同。不需要抗碰撞。
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// `config.json` 的修改时间，用来判断要不要重读。
fn config_stamp() -> Option<SystemTime> {
    std::fs::metadata(client::config_path())
        .and_then(|m| m.modified())
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(cmds: Vec<Cmd>) -> Vec<String> {
        let (tx, rx) = channel();
        let mut it = cmds.into_iter();
        let first = it.next().unwrap();
        for c in it {
            tx.send(c).unwrap();
        }
        coalesce(first, &rx)
            .iter()
            .map(|c| match c {
                Cmd::Transport(a) => action_name(*a).to_string(),
                Cmd::Volume(d) => format!("vol{d:+}"),
                Cmd::Mute => "mute".into(),
            })
            .collect()
    }

    #[test]
    fn coalesces_adjacent_volume_only() {
        assert_eq!(
            drain(vec![
                Cmd::Volume(5),
                Cmd::Volume(5),
                Cmd::Volume(-5),
                Cmd::Transport(Transport::Next),
                Cmd::Volume(5)
            ]),
            ["vol+5", "next", "vol+5"]
        );
        assert_eq!(
            drain(vec![
                Cmd::Transport(Transport::Next),
                Cmd::Transport(Transport::Next)
            ]),
            ["next", "next"]
        );
        assert_eq!(drain(vec![Cmd::Mute]), ["mute"]);
    }

    #[test]
    fn fnv_distinguishes() {
        assert_ne!(fnv(b"a"), fnv(b"b"));
        assert_eq!(fnv(b"abc"), fnv(b"abc"));
    }
}
