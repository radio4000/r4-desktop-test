//! Broadcasts: which channels are live, and following one in sync.
//! A thread polls the broadcast table for who's on air, and while you're tuned in holds a Supabase Realtime
//! websocket to the broadcaster's state, the same topics r4-svelte's listener joins. The broadcaster sends its
//! state on every change and every 5 seconds; the row in the table lags pauses and seeks by up to 15.
use crate::channels::ANON_KEY;
use crate::player::{self, Command};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

const HOST: &str = "oupgudlkspsmzkmeovlh.supabase.co";
/// How often the list of who's live is fetched again.
const LIST_EVERY: Duration = Duration::from_secs(15);
/// A broadcaster rewrites its row every 15 to 20 seconds; one not rewritten for this long has gone without stopping.
const STALE_ROW: Duration = Duration::from_secs(120);
/// The broadcaster sends its state every 5 seconds; this long without any and it's off air.
const SILENCE: Duration = Duration::from_secs(20);
/// Phoenix drops a socket that doesn't beat within 60 seconds.
const HEARTBEAT: Duration = Duration::from_secs(25);
/// Further apart than this, the listener seeks to the broadcaster, as r4-svelte does.
const DRIFT: f64 = 2.0;
/// After a seek, mpv gets this long to land before drift counts again.
const SETTLE: Duration = Duration::from_secs(3);

/// A channel on air.
#[derive(Clone, Debug, PartialEq)]
pub struct OnAir {
    pub id: String,
    pub slug: String,
    /// When its broadcaster last rewrote the row, in Unix milliseconds.
    since: i64,
}

/// The broadcaster's deck as of a state message, with its position measured against our own clock.
#[derive(Clone, Debug, PartialEq)]
pub struct Deck {
    pub track: Option<Track>,
    pub playing: bool,
    /// Seconds into the track when the state arrived.
    at: Option<f64>,
    speed: f64,
    heard: Instant,
}

impl Deck {
    /// Where the broadcaster is now.
    pub fn position(&self, now: Instant) -> Option<f64> {
        let at = self.at?;
        Some(if self.playing {
            at + now.saturating_duration_since(self.heard).as_secs_f64() * self.speed
        } else {
            at
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Track {
    Playable {
        url: String,
        title: String,
    },
    /// SoundCloud and the rest, which the app doesn't play.
    Unplayable {
        title: String,
    },
}

/// What the player was last told, so each change is sent once.
#[derive(Clone, Debug, PartialEq)]
enum Shown {
    Track(String),
    Held(String),
}

/// The broadcast you're tuned in to.
pub struct Follow {
    pub id: String,
    pub slug: String,
    pub name: String,
    deck: Option<Deck>,
    off_air: bool,
    /// Paused by you: the deck keeps coming, the player doesn't follow it.
    pub listening: bool,
    shown: Option<Shown>,
    last_seek: Option<Instant>,
}

enum Ask {
    Follow(String),
    Leave,
}

enum Heard {
    OnAir(Vec<OnAir>),
    Deck(String, Deck),
    OffAir(String),
}

pub struct Live {
    tx: Option<mpsc::Sender<Ask>>,
    rx: Option<mpsc::Receiver<Heard>>,
    pub on_air: Vec<OnAir>,
    pub follow: Option<Follow>,
    /// Broadcasts heard ending, by channel id, with their row's time then: a row left behind
    /// stays off the list until its broadcaster writes it again.
    ended: HashMap<String, i64>,
}

impl Live {
    pub fn start(wake: impl Fn() + Send + Sync + 'static) -> Self {
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        let (tx, asks) = mpsc::channel();
        let (heard, rx) = mpsc::channel();
        std::thread::spawn(move || listen(asks, heard, wake));
        Self {
            tx: Some(tx),
            rx: Some(rx),
            on_air: Vec::new(),
            follow: None,
            ended: HashMap::new(),
        }
    }

    /// No thread and nobody live, for the demo.
    pub fn fixed() -> Self {
        Self {
            tx: None,
            rx: None,
            on_air: Vec::new(),
            follow: None,
            ended: HashMap::new(),
        }
    }

    pub fn poll_updates(&mut self) {
        let Some(rx) = &self.rx else { return };
        while let Ok(h) = rx.try_recv() {
            match h {
                Heard::OnAir(list) => {
                    self.ended
                        .retain(|id, since| list.iter().any(|o| &o.id == id && o.since <= *since));
                    self.on_air = list
                        .into_iter()
                        .filter(|o| !self.ended.contains_key(&o.id))
                        .collect();
                }
                Heard::Deck(id, deck) => {
                    if let Some(f) = self.follow.as_mut().filter(|f| f.id == id) {
                        f.deck = Some(deck);
                        f.off_air = false;
                    }
                }
                Heard::OffAir(id) => {
                    if let Some(o) = self.on_air.iter().find(|o| o.id == id) {
                        self.ended.insert(id.clone(), o.since);
                    }
                    self.on_air.retain(|o| o.id != id);
                    if let Some(f) = self.follow.as_mut().filter(|f| f.id == id) {
                        f.off_air = true;
                    }
                }
            }
        }
    }

    pub fn find(&self, slug: &str) -> Option<&OnAir> {
        self.on_air.iter().find(|o| o.slug == slug)
    }

    /// Tune in to `slug` if it's on air; false if it isn't.
    pub fn tune_in(&mut self, slug: &str, name: &str) -> bool {
        let Some(on) = self.find(slug).cloned() else {
            return false;
        };
        self.send(Ask::Follow(on.id.clone()));
        self.follow = Some(Follow {
            id: on.id,
            slug: on.slug,
            name: name.to_owned(),
            deck: None,
            off_air: false,
            listening: true,
            shown: None,
            last_seek: None,
        });
        true
    }

    pub fn leave(&mut self) {
        if self.follow.take().is_some() {
            self.send(Ask::Leave);
        }
    }

    /// Tuned in and following along.
    pub fn listening(&self) -> bool {
        self.follow
            .as_ref()
            .is_some_and(|f| f.listening && !f.off_air)
    }

    pub fn off_air(&self) -> bool {
        self.follow.as_ref().is_some_and(|f| f.off_air)
    }

    /// Stop following without leaving, or catch up again.
    pub fn set_listening(&mut self, on: bool) {
        if let Some(f) = &mut self.follow {
            f.listening = on;
            f.last_seek = None;
        }
    }

    /// What the player should do to match the broadcast, if anything.
    pub fn sync(&mut self, s: &player::State, now: Instant) -> Option<Command> {
        let f = self.follow.as_mut()?;
        if !f.listening {
            return None;
        }
        let hold = |f: &mut Follow, title: String| {
            let shown = Some(Shown::Held(title.clone()));
            (f.shown != shown).then(|| {
                log::info!("live: {title}");
                f.shown = shown;
                Command::Hold {
                    channel: f.slug.clone(),
                    name: f.name.clone(),
                    title,
                }
            })
        };
        if f.off_air {
            return hold(f, "Off air".into());
        }
        let Some(deck) = f.deck.clone() else {
            return hold(f, "Tuning in…".into());
        };
        let at = deck.position(now);
        let (url, title) = match deck.track {
            None => return hold(f, "Nothing playing".into()),
            Some(Track::Unplayable { title }) => {
                return hold(f, format!("Skipped, can't play: {title}"));
            }
            Some(Track::Playable { url, title }) => (url, title),
        };
        if f.shown.as_ref() != Some(&Shown::Track(url.clone())) {
            f.shown = Some(Shown::Track(url.clone()));
            f.last_seek = Some(now);
            log::info!("live: tune to {title} at {:.1}s", at.unwrap_or(0.0));
            return Some(Command::Live {
                channel: f.slug.clone(),
                name: f.name.clone(),
                url,
                title,
                start: at.unwrap_or(0.0),
                paused: !deck.playing,
            });
        }
        // Loading, or a track mpv couldn't play: wait for the broadcaster's next one.
        if s.loading() || !s.live || s.held {
            return None;
        }
        if s.paused == deck.playing {
            log::info!("live: {}", if deck.playing { "play" } else { "pause" });
            return Some(Command::Pause(!deck.playing));
        }
        let settled = f.last_seek.is_none_or(|t| now.duration_since(t) > SETTLE);
        if let Some(at) = at
            && settled
            && (s.pos - at).abs() > DRIFT
        {
            f.last_seek = Some(now);
            log::info!("live: seek from {:.1}s to {at:.1}s", s.pos);
            return Some(Command::Seek(at));
        }
        None
    }
}

impl Live {
    fn send(&self, a: Ask) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(a);
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The thread: the list on a timer, and the socket while following.
fn listen(
    asks: mpsc::Receiver<Ask>,
    heard: mpsc::Sender<Heard>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let say = |h: Heard| {
        let _ = heard.send(h);
        wake();
    };
    let mut next_list = Instant::now();
    let mut following: Option<String> = None;
    let mut socket: Option<Socket> = None;
    let mut retry_at = Instant::now();
    let mut tracks = Tracks::default();
    loop {
        loop {
            match asks.try_recv() {
                Ok(Ask::Follow(id)) => {
                    following = Some(id);
                    socket = None;
                    retry_at = Instant::now();
                }
                Ok(Ask::Leave) => {
                    following = None;
                    socket = None;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        if Instant::now() >= next_list {
            match on_air() {
                Ok(list) => {
                    let slugs: Vec<&str> = list.iter().map(|o| o.slug.as_str()).collect();
                    log::debug!("on air: {}", slugs.join(", "));
                    say(Heard::OnAir(list));
                }
                Err(e) => log::warn!("could not load who's live: {e}"),
            }
            next_list = Instant::now() + LIST_EVERY;
        }
        if let Some(id) = &following
            && socket.is_none()
            && Instant::now() >= retry_at
        {
            match Socket::open(id) {
                Ok(s) => socket = Some(s),
                Err(e) => {
                    log::warn!("could not reach the broadcast: {e}");
                    retry_at = Instant::now() + Duration::from_secs(3);
                }
            }
        }
        let Some(s) = &mut socket else {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        let id = s.channel.clone();
        match s.read() {
            Ok(Some(Got::State(decks, seq))) => match pick(&decks) {
                Some(d) => say(Heard::Deck(id, deck(d, seq, &mut tracks))),
                None => say(Heard::Deck(
                    id,
                    Deck {
                        track: None,
                        playing: false,
                        at: None,
                        speed: 1.0,
                        heard: Instant::now(),
                    },
                )),
            },
            Ok(Some(Got::Ended)) => {
                log::info!("broadcast ended");
                say(Heard::OffAir(id));
                following = None;
                socket = None;
            }
            Ok(None) => {
                if s.heard.elapsed() > SILENCE {
                    log::info!("broadcast went silent");
                    say(Heard::OffAir(id));
                    following = None;
                    socket = None;
                }
            }
            Err(e) => {
                log::warn!("broadcast connection lost: {e}");
                socket = None;
                retry_at = Instant::now() + Duration::from_secs(2);
            }
        }
    }
}

/// Channels on air whose broadcaster still rewrites its row.
fn on_air() -> Result<Vec<OnAir>, String> {
    let url = format!(
        "https://{HOST}/rest/v1/broadcast?select=channel_id,track_played_at,channels(slug)"
    );
    let body = ureq::get(&url)
        .header("apikey", ANON_KEY)
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let rows: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    Ok(fresh_rows(&rows, now_ms()))
}

fn fresh_rows(rows: &Value, now: i64) -> Vec<OnAir> {
    let stale = STALE_ROW.as_millis() as i64;
    rows.as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let since = millis(&r["track_played_at"]).filter(|t| now - t < stale)?;
            Some(OnAir {
                id: r["channel_id"].as_str()?.to_owned(),
                slug: r["channels"]["slug"].as_str()?.to_owned(),
                since,
            })
        })
        .collect()
}

/// The deck a listener follows: the first one playing, else the first. The web app can broadcast several at once.
fn pick(decks: &Value) -> Option<&Value> {
    let decks = decks.as_array()?;
    decks
        .iter()
        .find(|d| d["is_playing"].as_bool() == Some(true))
        .or(decks.first())
}

/// One deck of a state message sent at `seq`, the broadcaster's clock in milliseconds.
fn deck(d: &Value, seq: Option<i64>, tracks: &mut Tracks) -> Deck {
    let heard = Instant::now();
    Deck {
        track: tracks.get(d),
        playing: d["is_playing"].as_bool() == Some(true),
        at: position(d, seq.unwrap_or_else(now_ms)),
        speed: d["speed"].as_f64().unwrap_or(1.0),
        heard,
    }
}

/// Seconds into the track at `now` on the broadcaster's clock, as r4-svelte's calculateSeekTime works it out.
/// Measuring against the broadcaster's own send time keeps a skewed clock on either end out of it.
fn position(d: &Value, now: i64) -> Option<f64> {
    let speed = d["speed"].as_f64().unwrap_or(1.0);
    let playing = d["is_playing"].as_bool() == Some(true);
    if let Some(seek) = d["seek_position"].as_f64() {
        return Some(match millis(&d["seeked_at"]) {
            Some(at) if playing => seek + ((now - at).max(0) as f64 / 1000.0) * speed,
            _ => seek,
        });
    }
    let started = millis(&d["track_played_at"])?;
    Some((now - started).max(0) as f64 / 1000.0 * speed)
}

/// Track ids looked up once each.
#[derive(Default)]
struct Tracks(HashMap<String, Option<Track>>);

impl Tracks {
    fn get(&mut self, d: &Value) -> Option<Track> {
        // Tracks that aren't in the database come with their url and title.
        if let Some(url) = d["track_url"].as_str() {
            let title = d["track_title"].as_str().unwrap_or(url);
            return Some(track(url, title, None));
        }
        let id = d["track_id"].as_str()?;
        if let Some(t) = self.0.get(id) {
            return t.clone();
        }
        let t = lookup(id)
            .map_err(|e| log::warn!("could not look up live track {id}: {e}"))
            .ok()?;
        self.0.insert(id.to_owned(), t.clone());
        t
    }
}

fn lookup(id: &str) -> Result<Option<Track>, String> {
    let url = format!("https://{HOST}/rest/v1/tracks?select=title,url,provider");
    let body = ureq::get(&url)
        .query("id", format!("eq.{id}"))
        .header("apikey", ANON_KEY)
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let rows: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let row = &rows[0];
    Ok(row["url"].as_str().map(|url| {
        track(
            url,
            row["title"].as_str().unwrap_or(url),
            row["provider"].as_str(),
        )
    }))
}

/// Playable when it's YouTube, as in the tracklists.
fn track(url: &str, title: &str, provider: Option<&str>) -> Track {
    let youtube = provider.map_or_else(
        || url.contains("youtube.com/") || url.contains("youtu.be/"),
        |p| p == "youtube",
    );
    if youtube {
        Track::Playable {
            url: url.to_owned(),
            title: title.to_owned(),
        }
    } else {
        Track::Unplayable {
            title: title.to_owned(),
        }
    }
}

/// "2026-12-01T16:16:51.966Z" or "…+00:00" as Unix milliseconds.
fn millis(v: &Value) -> Option<i64> {
    let s = v.as_str()?;
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut rest = &s[19..];
    let mut ms = 0;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(frac.len());
        let padded = format!("{:0<3}", &frac[..digits]);
        ms = padded[..3].parse::<i64>().ok()?;
        rest = &frac[digits..];
    }
    let offset = match rest {
        "" | "Z" => 0,
        _ => {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = rest.get(4..6)?.parse().ok()?;
            sign * (oh * 60 + om)
        }
    };
    // Days from the civil date, after Howard Hinnant.
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(((days * 24 + h) * 60 + mi - offset) * 60_000 + sec * 1000 + ms)
}

enum Got {
    /// The broadcaster's decks, and when it sent them.
    State(Value, Option<i64>),
    Ended,
}

/// One websocket to Realtime, joined to a broadcaster's state and its row.
struct Socket {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    channel: String,
    refs: u64,
    beat: Instant,
    /// When state last arrived, or when the socket opened.
    heard: Instant,
    last_seq: i64,
}

impl Socket {
    fn open(channel: &str) -> Result<Self, String> {
        let url = format!("wss://{HOST}/realtime/v1/websocket?apikey={ANON_KEY}&vsn=1.0.0");
        let (mut ws, _) = tungstenite::connect(url).map_err(|e| e.to_string())?;
        // Reads give up after a moment, so the thread can beat and take asks.
        let timeout = Some(Duration::from_millis(200));
        match ws.get_mut() {
            MaybeTlsStream::Rustls(s) => s.sock.set_read_timeout(timeout),
            MaybeTlsStream::Plain(s) => s.set_read_timeout(timeout),
            _ => Ok(()),
        }
        .map_err(|e| e.to_string())?;
        let mut s = Socket {
            ws,
            channel: channel.to_owned(),
            refs: 0,
            beat: Instant::now(),
            heard: Instant::now(),
            last_seq: 0,
        };
        let config = |changes: Value| {
            json!({
                "config": {
                    "broadcast": {"ack": false, "self": false},
                    "presence": {"key": "", "enabled": false},
                    "postgres_changes": changes,
                    "private": false,
                },
                "access_token": ANON_KEY,
            })
        };
        s.push(&s.state_topic(), "phx_join", config(json!([])))?;
        let filter = format!("channel_id=eq.{channel}");
        s.push(
            &s.table_topic(),
            "phx_join",
            config(
                json!([{"event": "*", "schema": "public", "table": "broadcast", "filter": filter}]),
            ),
        )?;
        Ok(s)
    }

    fn state_topic(&self) -> String {
        format!("realtime:broadcast-state:{}", self.channel)
    }

    fn table_topic(&self) -> String {
        format!("realtime:broadcast-table:{}", self.channel)
    }

    fn push(&mut self, topic: &str, event: &str, payload: Value) -> Result<(), String> {
        self.refs += 1;
        let m = json!({"topic": topic, "event": event, "payload": payload, "ref": self.refs.to_string()});
        self.ws
            .send(Message::text(m.to_string()))
            .map_err(|e| e.to_string())
    }

    /// What arrived within a moment, if it matters.
    fn read(&mut self) -> Result<Option<Got>, String> {
        if self.beat.elapsed() > HEARTBEAT {
            self.push("phoenix", "heartbeat", json!({}))?;
            self.beat = Instant::now();
        }
        let text = match self.ws.read() {
            Ok(Message::Text(t)) => t,
            Ok(_) => return Ok(None),
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.to_string()),
        };
        let m: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let state = self.state_topic();
        match m["event"].as_str() {
            Some("phx_reply") if m["topic"] == state.as_str() => {
                if m["payload"]["status"] != "ok" {
                    return Err(format!("join refused: {}", m["payload"]));
                }
                // Ask the broadcaster for its state rather than wait up to 5 seconds for it.
                let channel = self.channel.clone();
                self.push(
                    &state,
                    "broadcast",
                    json!({"type": "broadcast", "event": "request_state", "payload": {"channel_id": channel}}),
                )?;
                Ok(None)
            }
            Some("broadcast") if m["payload"]["event"] == "state" => {
                let p = &m["payload"]["payload"];
                let seq = p["seq"].as_i64();
                if let Some(seq) = seq {
                    // Messages can overtake each other; an older state is no news.
                    if seq <= self.last_seq {
                        return Ok(None);
                    }
                    self.last_seq = seq;
                }
                self.heard = Instant::now();
                Ok(Some(Got::State(p["decks"].clone(), seq)))
            }
            Some("postgres_changes") if m["payload"]["data"]["type"] == "DELETE" => {
                Ok(Some(Got::Ended))
            }
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(live: bool, paused: bool, pos: f64) -> player::State {
        player::State {
            queue: Some("a".into()),
            live,
            paused,
            pos,
            dur: Some(200.0),
            ..player::State::default()
        }
    }

    fn following(deck: Option<Deck>) -> Live {
        let mut live = Live::fixed();
        live.on_air = vec![OnAir {
            id: "id".into(),
            slug: "a".into(),
            since: 1,
        }];
        assert!(live.tune_in("a", "A"));
        live.follow.as_mut().unwrap().deck = deck;
        live
    }

    fn playing(url: &str, at: f64, playing: bool, heard: Instant) -> Deck {
        Deck {
            track: Some(Track::Playable {
                url: url.into(),
                title: url.into(),
            }),
            playing,
            at: Some(at),
            speed: 1.0,
            heard,
        }
    }

    #[test]
    fn reads_supabase_timestamps() {
        let at = |s: &str| millis(&json!(s));
        assert_eq!(at("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(at("2026-12-01T16:16:51.966Z"), Some(1_796_141_811_966));
        assert_eq!(at("2026-12-01T16:19:27.02+00:00"), Some(1_796_141_967_020));
        assert_eq!(at("2026-12-01T18:19:27+02:00"), Some(1_796_141_967_000));
        assert_eq!(at("nonsense"), None);
    }

    #[test]
    fn position_runs_from_the_last_seek_on_the_broadcasters_clock() {
        let d = json!({"is_playing": true, "seek_position": 10.0, "seeked_at": "1970-01-01T00:00:01Z", "speed": 1});
        assert_eq!(position(&d, 6_000), Some(15.0));
        let paused = json!({"is_playing": false, "seek_position": 10.0, "seeked_at": "1970-01-01T00:00:01Z"});
        assert_eq!(position(&paused, 6_000), Some(10.0));
        let fresh = json!({"is_playing": true, "track_played_at": "1970-01-01T00:00:02Z"});
        assert_eq!(position(&fresh, 4_500), Some(2.5));
    }

    #[test]
    fn follows_the_first_playing_deck() {
        let decks = json!([{"index": 0, "is_playing": false}, {"index": 1, "is_playing": true}]);
        assert_eq!(pick(&decks).unwrap()["index"], 1);
        let idle = json!([{"index": 0, "is_playing": false}, {"index": 1}]);
        assert_eq!(pick(&idle).unwrap()["index"], 0);
        assert!(pick(&json!([])).is_none());
    }

    #[test]
    fn drops_rows_nobody_has_rewritten() {
        let rows = json!([
            {"channel_id": "1", "track_played_at": "1970-01-01T00:00:50Z", "channels": {"slug": "fresh"}},
            {"channel_id": "2", "track_played_at": "1970-01-01T00:00:01Z", "channels": {"slug": "stale"}},
        ]);
        let list = fresh_rows(&rows, 130_000);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].slug, "fresh");
    }

    #[test]
    fn an_ended_broadcast_stays_off_the_list_until_its_row_moves() {
        let (tx, rx) = mpsc::channel();
        let mut live = following(None);
        live.rx = Some(rx);
        let on = |since| OnAir {
            id: "id".into(),
            slug: "a".into(),
            since,
        };
        tx.send(Heard::OffAir("id".into())).unwrap();
        live.poll_updates();
        assert!(live.off_air() && live.find("a").is_none());
        tx.send(Heard::OnAir(vec![on(1)])).unwrap();
        live.poll_updates();
        assert!(live.find("a").is_none(), "the row left behind");
        tx.send(Heard::OnAir(vec![on(2)])).unwrap();
        live.poll_updates();
        assert!(live.find("a").is_some(), "back on air");
    }

    #[test]
    fn only_youtube_plays() {
        assert!(matches!(
            track("https://youtu.be/x", "x", None),
            Track::Playable { .. }
        ));
        assert!(matches!(
            track("https://soundcloud.com/a/b", "b", Some("soundcloud")),
            Track::Unplayable { .. }
        ));
    }

    #[test]
    fn tunes_in_at_the_broadcasters_position_then_follows_pause_and_seek() {
        let t0 = Instant::now();
        let mut live = following(None);
        let s = player::State::default();
        assert!(
            matches!(live.sync(&s, t0), Some(Command::Hold { title, .. }) if title == "Tuning in…")
        );
        assert!(live.sync(&s, t0).is_none(), "holds once");

        live.follow.as_mut().unwrap().deck = Some(playing("u1", 30.0, true, t0));
        let now = t0 + Duration::from_secs(2);
        match live.sync(&s, now) {
            Some(Command::Live { url, start, .. }) => {
                assert_eq!(url, "u1");
                assert!((start - 32.0).abs() < 0.01);
            }
            _ => panic!("expected a live load"),
        }
        // Loaded but 5 seconds behind, once mpv has had time to settle.
        let later = now + SETTLE + Duration::from_secs(1);
        assert!(
            matches!(live.sync(&state(true, false, 31.0), later), Some(Command::Seek(at)) if at > 35.0)
        );
        // Close enough.
        let check = later + SETTLE * 2;
        let at = 30.0 + (check - t0).as_secs_f64();
        assert!(live.sync(&state(true, false, at - 1.0), check).is_none());

        live.follow.as_mut().unwrap().deck = Some(playing("u1", 40.0, false, later));
        assert!(matches!(
            live.sync(&state(true, false, 40.0), later),
            Some(Command::Pause(true))
        ));
    }

    #[test]
    fn a_new_track_loads_and_an_unplayable_one_holds_visibly() {
        let t0 = Instant::now();
        let mut live = following(Some(playing("u1", 0.0, true, t0)));
        assert!(matches!(
            live.sync(&state(true, false, 0.0), t0),
            Some(Command::Live { .. })
        ));
        live.follow.as_mut().unwrap().deck = Some(playing("u2", 0.0, true, t0));
        assert!(
            matches!(live.sync(&state(true, false, 0.0), t0), Some(Command::Live { url, .. }) if url == "u2")
        );
        live.follow.as_mut().unwrap().deck = Some(Deck {
            track: Some(Track::Unplayable {
                title: "Cloud".into(),
            }),
            ..playing("", 0.0, true, t0)
        });
        assert!(matches!(
            live.sync(&state(true, false, 0.0), t0),
            Some(Command::Hold { title, .. }) if title.contains("Cloud")
        ));
    }

    #[test]
    fn off_air_holds_and_paused_listeners_are_left_alone() {
        let t0 = Instant::now();
        let mut live = following(Some(playing("u1", 0.0, true, t0)));
        live.sync(&state(true, false, 0.0), t0);
        live.set_listening(false);
        assert!(live.sync(&state(true, true, 0.0), t0).is_none());
        assert!(!live.listening());
        live.follow.as_mut().unwrap().off_air = true;
        live.set_listening(true);
        assert!(live.off_air());
        assert!(matches!(
            live.sync(&state(true, true, 0.0), t0),
            Some(Command::Hold { title, .. }) if title == "Off air"
        ));
    }
}
