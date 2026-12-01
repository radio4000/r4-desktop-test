//! Broadcasts: which channels are live, and following one in sync.
//! A thread polls the broadcast table for who's on air, and while you're tuned in holds a Supabase Realtime
//! websocket to the broadcaster's state, the same topics r4-svelte's listener joins. The broadcaster sends its
//! state on every change and every 5 seconds; the row in the table lags pauses and seeks by up to 15.
use crate::channels::ANON_KEY;
use crate::player::{self, Command};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

const HOST: &str = "oupgudlkspsmzkmeovlh.supabase.co";
/// How often the list of who's live is fetched again.
const LIST_EVERY: Duration = Duration::from_secs(15);
/// A broadcaster rewrites its row every 15 to 20 seconds; one not rewritten for this long has gone without stopping.
const STALE_ROW: Duration = Duration::from_secs(120);
/// The broadcaster sends its state every 5 seconds; this long without any and it's off air,
/// whatever the connection is doing.
const SILENCE: Duration = Duration::from_secs(20);
/// Without a fresh list of who's live for this long, the list shows nobody live.
const UNLISTED: Duration = Duration::from_secs(45);
/// Longest any one network step may take: a request, the websocket's handshake, a write.
const NETWORK: Duration = Duration::from_secs(10);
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
    /// Which deck this is and how many there are, when the broadcaster has more than one.
    pub of: Option<(usize, usize)>,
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
    /// The broadcast ended, or went quiet for [`SILENCE`].
    off_air: bool,
    /// The broadcaster stopped it.
    ended: bool,
    tuned: Instant,
    /// Paused by you: the deck keeps coming, the player doesn't follow it.
    pub listening: bool,
    shown: Option<Shown>,
    /// The loaded track has caught up with the broadcaster and been let play.
    joined: bool,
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
                    }
                }
                Heard::OffAir(id) => {
                    if let Some(o) = self.on_air.iter().find(|o| o.id == id) {
                        self.ended.insert(id.clone(), o.since);
                    }
                    self.on_air.retain(|o| o.id != id);
                    if let Some(f) = self.follow.as_mut().filter(|f| f.id == id) {
                        (f.ended, f.off_air) = (true, true);
                    }
                }
            }
        }
    }

    /// Who the channel list shows live: not the one you're tuned in to once it's gone off air.
    pub fn live_slugs(&self) -> Vec<String> {
        let gone = self.follow.as_ref().filter(|f| f.off_air).map(|f| &f.id);
        self.on_air
            .iter()
            .filter(|o| Some(&o.id) != gone)
            .map(|o| o.slug.clone())
            .collect()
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
            ended: false,
            tuned: Instant::now(),
            listening: true,
            shown: None,
            joined: false,
            last_seek: None,
        });
        true
    }

    /// Stop following. One that went off air stays off the list until its broadcaster is heard again,
    /// so playing it next shuffles its tracks rather than tuning in to silence.
    pub fn leave(&mut self) {
        let Some(f) = self.follow.take() else { return };
        self.send(Ask::Leave);
        if f.off_air {
            if let Some(o) = self.on_air.iter().find(|o| o.id == f.id) {
                self.ended.insert(f.id.clone(), o.since);
            }
            self.on_air.retain(|o| o.id != f.id);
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
            // Back in step before the audio comes back.
            f.joined = false;
        }
    }

    /// What the player should do to match the broadcast, if anything.
    pub fn sync(&mut self, s: &player::State, now: Instant) -> Option<Command> {
        let f = self.follow.as_mut()?;
        // Off air a fixed time after the broadcaster was last heard, however the connection is doing.
        let heard = f.deck.as_ref().map_or(f.tuned, |d| d.heard);
        f.off_air = f.ended || now.saturating_duration_since(heard) > SILENCE;
        if !f.listening {
            return None;
        }
        let name = match f.deck.as_ref().and_then(|d| d.of) {
            Some((i, n)) => format!("{} · deck {i} of {n}", f.name),
            None => f.name.clone(),
        };
        let hold = |f: &mut Follow, title: String| {
            let shown = Some(Shown::Held(title.clone()));
            (f.shown != shown).then(|| {
                log::info!("live: {title}");
                f.shown = shown;
                Command::Hold {
                    channel: f.slug.clone(),
                    name: name.clone(),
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
            f.joined = false;
            log::info!("live: tune to {title} at {:.1}s", at.unwrap_or(0.0));
            // Loaded paused, to be let play once it has caught up with the time loading took.
            return Some(Command::Live {
                channel: f.slug.clone(),
                name,
                url,
                title,
                start: at.unwrap_or(0.0),
                paused: true,
            });
        }
        // Loading, or a track mpv couldn't play: wait for the broadcaster's next one.
        if s.loading() || !s.live || s.held {
            return None;
        }
        if !f.joined {
            f.joined = true;
            f.last_seek = Some(now);
            log::info!(
                "live: join at {:.1}s, loaded at {:.1}s",
                at.unwrap_or(s.pos),
                s.pos
            );
            return Some(Command::Join {
                at: at.unwrap_or(s.pos),
                paused: !deck.playing,
            });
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
    let mut listed = Instant::now();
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
                    listed = Instant::now();
                }
                Err(e) => {
                    log::warn!("could not load who's live: {e}");
                    // Offline a while: nobody can be shown live on what we no longer know.
                    if listed.elapsed() > UNLISTED {
                        say(Heard::OnAir(Vec::new()));
                    }
                }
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
                Some((d, of)) => say(Heard::Deck(id, deck(d, of, seq, &mut tracks))),
                None => say(Heard::Deck(
                    id,
                    Deck {
                        track: None,
                        playing: false,
                        at: None,
                        speed: 1.0,
                        heard: Instant::now(),
                        of: None,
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
                // A socket that hears nothing may be dead without saying so; try a fresh one.
                // Off air is the window's call, timed from the broadcaster's last word.
                if s.heard.elapsed() > SILENCE {
                    log::info!("broadcast quiet, reconnecting");
                    socket = None;
                    retry_at = Instant::now() + Duration::from_secs(3);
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

/// Requests that give up after [`NETWORK`], so a stalled one can't hold up following.
fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(NETWORK))
        .build()
        .into()
}

/// Channels on air whose broadcaster still rewrites its row.
fn on_air() -> Result<Vec<OnAir>, String> {
    let url = format!(
        "https://{HOST}/rest/v1/broadcast?select=channel_id,track_played_at,channels(slug)"
    );
    let body = agent()
        .get(&url)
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
/// With it, which deck that is and how many there are, when there's more than one.
fn pick(decks: &Value) -> Option<(&Value, Option<(usize, usize)>)> {
    let decks = decks.as_array()?;
    let i = decks
        .iter()
        .position(|d| d["is_playing"].as_bool() == Some(true))
        .unwrap_or(0);
    let of = (decks.len() > 1).then_some((i + 1, decks.len()));
    Some((decks.get(i)?, of))
}

/// One deck of a state message sent at `seq`, the broadcaster's clock in milliseconds.
fn deck(d: &Value, of: Option<(usize, usize)>, seq: Option<i64>, tracks: &mut Tracks) -> Deck {
    let heard = Instant::now();
    Deck {
        of,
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
    let body = agent()
        .get(&url)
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
        // Every step is bounded: connecting, each read and write of the handshake, and later writes.
        let addr = (HOST, 443)
            .to_socket_addrs()
            .map_err(|e| e.to_string())?
            .next()
            .ok_or("no address")?;
        let tcp = TcpStream::connect_timeout(&addr, NETWORK).map_err(|e| e.to_string())?;
        tcp.set_read_timeout(Some(NETWORK))
            .and_then(|_| tcp.set_write_timeout(Some(NETWORK)))
            .map_err(|e| e.to_string())?;
        let (mut ws, _) = tungstenite::client_tls(url, tcp).map_err(|e| e.to_string())?;
        // From now reads give up after a moment, so the thread can beat and take asks.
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
            of: None,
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
        let (d, of) = pick(&decks).unwrap();
        assert_eq!((&d["index"], of), (&json!(1), Some((2, 2))));
        let idle = json!([{"index": 0, "is_playing": false}, {"index": 1}]);
        assert_eq!(pick(&idle).unwrap().0["index"], 0);
        assert_eq!(pick(&json!([{"index": 0}])).unwrap().1, None);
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
            Some(Command::Live {
                url, start, paused, ..
            }) => {
                assert_eq!(url, "u1");
                assert!((start - 32.0).abs() < 0.01);
                assert!(paused, "silent until it has caught up");
            }
            _ => panic!("expected a live load"),
        }
        // Loading took 2 seconds: it joins where the broadcaster is by then, playing.
        let loaded = now + Duration::from_secs(2);
        match live.sync(&state(true, true, 32.0), loaded) {
            Some(Command::Join { at, paused }) => {
                assert!((at - 34.0).abs() < 0.01);
                assert!(!paused);
            }
            _ => panic!("expected a join"),
        }
        // Then 5 seconds behind, once mpv has had time to settle.
        let later = loaded + SETTLE + Duration::from_secs(1);
        assert!(
            matches!(live.sync(&state(true, false, 31.0), later), Some(Command::Seek(at)) if at > 35.0)
        );
        // Close enough.
        let check = later + SETTLE * 2;
        let at = 30.0 + (check - t0).as_secs_f64();
        live.follow.as_mut().unwrap().deck = Some(playing("u1", at, true, check));
        assert!(live.sync(&state(true, false, at - 1.0), check).is_none());

        live.follow.as_mut().unwrap().deck = Some(playing("u1", 40.0, false, check));
        assert!(matches!(
            live.sync(&state(true, false, 40.0), check),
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
        live.follow.as_mut().unwrap().ended = true;
        live.set_listening(true);
        live.sync(&state(true, true, 0.0), t0);
        assert!(live.off_air());
        // The Hold went out with the sync above; it isn't sent twice.
        assert!(live.sync(&state(true, true, 0.0), t0).is_none());
        assert!(matches!(
            live.follow.as_ref().unwrap().shown,
            Some(Shown::Held(ref t)) if t == "Off air"
        ));
    }

    #[test]
    fn off_air_once_the_broadcaster_is_quiet_however_the_socket_is() {
        let t0 = Instant::now();
        let mut live = following(Some(playing("u1", 0.0, true, t0)));
        live.sync(&state(true, true, 0.0), t0);
        live.sync(&state(true, true, 0.0), t0 + Duration::from_secs(2));
        let quiet = t0 + SILENCE + Duration::from_secs(1);
        assert!(matches!(
            live.sync(&state(true, false, 21.0), quiet),
            Some(Command::Hold { title, .. }) if title == "Off air"
        ));
        assert!(live.off_air() && !live.listening());
        // Heard again: back on air, the track loaded afresh.
        live.follow.as_mut().unwrap().deck = Some(playing("u2", 0.0, true, quiet));
        assert!(matches!(
            live.sync(&state(true, true, 0.0), quiet),
            Some(Command::Live { .. })
        ));
        assert!(!live.off_air());
        // Never heard at all after tuning in.
        let mut silent = following(None);
        let t = silent.follow.as_ref().unwrap().tuned;
        silent.sync(&player::State::default(), t);
        assert!(matches!(
            silent.sync(&player::State::default(), t + SILENCE + Duration::from_secs(1)),
            Some(Command::Hold { title, .. }) if title == "Off air"
        ));
    }

    #[test]
    fn a_second_deck_shows_in_the_name() {
        let t0 = Instant::now();
        let mut live = following(Some(Deck {
            of: Some((2, 3)),
            ..playing("u1", 0.0, true, t0)
        }));
        assert!(matches!(
            live.sync(&state(true, true, 0.0), t0),
            Some(Command::Live { name, .. }) if name == "A · deck 2 of 3"
        ));
    }

    #[test]
    fn leaving_off_air_keeps_it_off_the_list() {
        let t0 = Instant::now();
        let mut live = following(None);
        live.follow.as_mut().unwrap().ended = true;
        live.sync(&player::State::default(), t0);
        live.leave();
        assert!(live.find("a").is_none());
        assert!(!live.tune_in("a", "A"));
    }
}
