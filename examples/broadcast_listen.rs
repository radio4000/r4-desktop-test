//! Spike: follow a live broadcast over Supabase Realtime, the way r4-svelte's
//! listener does, and poll the broadcast row beside it to compare lag.
//! cargo run --example broadcast_listen -- <channel_id>
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::{Message, stream::MaybeTlsStream};

const KEY: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJzdXBhYmFzZSIsInJlZiI6Im91cGd1ZGxrc3BzbXprbWVvdmxoIiwicm9sZSI6ImFub24iLCJpYXQiOjE3MTM0NTIwNzQsImV4cCI6MjAyOTAyODA3NH0.KAbKFBChJHtxTmOZM2pdeppIyNbcnQkEgSi6RA7OQdo";
const HOST: &str = "oupgudlkspsmzkmeovlh.supabase.co";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn iso_ms(v: &Value) -> Option<i64> {
    let s = v.as_str()?;
    let t = s.parse::<jiff::Timestamp>().ok()?;
    Some(t.as_millisecond())
}

/// The newest moment a deck's state changed, by the broadcaster's clock.
fn changed_at(deck: &Value) -> Option<i64> {
    [iso_ms(&deck["track_played_at"]), iso_ms(&deck["seeked_at"])]
        .into_iter()
        .flatten()
        .max()
}

fn summary(decks: &Value) -> String {
    decks
        .as_array()
        .map(|ds| {
            ds.iter()
                .map(|d| {
                    format!(
                        "{} {} seek={} changed={}",
                        d["track_title"]
                            .as_str()
                            .or(d["track_id"].as_str())
                            .unwrap_or("-")
                            .chars()
                            .take(10)
                            .collect::<String>(),
                        if d["is_playing"].as_bool() == Some(true) {
                            "playing"
                        } else {
                            "paused"
                        },
                        d["seek_position"],
                        changed_at(d).map(|t| t.to_string()).unwrap_or("-".into()),
                    )
                })
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .unwrap_or_default()
}

fn lag(decks: &Value) -> String {
    let at = decks
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(changed_at)
        .max();
    at.map(|t| format!("{}ms after change", now_ms() - t))
        .unwrap_or_default()
}

fn realtime(channel_id: String) {
    let url = format!("wss://{HOST}/realtime/v1/websocket?apikey={KEY}&vsn=1.0.0");
    let (mut ws, _) = tungstenite::connect(url).expect("connect");
    if let MaybeTlsStream::Rustls(s) = ws.get_mut() {
        s.sock
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
    }
    let send = |ws: &mut tungstenite::WebSocket<MaybeTlsStream<TcpStream>>, v: Value| {
        ws.send(Message::text(v.to_string())).expect("send");
    };
    let state = format!("realtime:broadcast-state:{channel_id}");
    let table = format!("realtime:broadcast-table:{channel_id}");
    let config = |pg: Value| json!({"config": {"broadcast": {"ack": false, "self": false}, "presence": {"key": "", "enabled": false}, "postgres_changes": pg, "private": false}, "access_token": KEY});
    send(
        &mut ws,
        json!({"topic": state, "event": "phx_join", "payload": config(json!([])), "ref": "1", "join_ref": "1"}),
    );
    send(
        &mut ws,
        json!({"topic": table, "event": "phx_join", "payload": config(json!([{"event": "*", "schema": "public", "table": "broadcast", "filter": format!("channel_id=eq.{channel_id}")}])), "ref": "2", "join_ref": "2"}),
    );
    let mut beat = Instant::now();
    let mut n = 10;
    let mut last_seq = 0;
    loop {
        if beat.elapsed() > Duration::from_secs(25) {
            n += 1;
            send(
                &mut ws,
                json!({"topic": "phoenix", "event": "heartbeat", "payload": {}, "ref": n.to_string()}),
            );
            beat = Instant::now();
        }
        let msg = match ws.read() {
            Ok(Message::Text(t)) => t,
            Ok(_) => continue,
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                continue;
            }
            Err(e) => panic!("realtime: {e}"),
        };
        let v: Value = serde_json::from_str(&msg).unwrap();
        match (v["topic"].as_str(), v["event"].as_str()) {
            (Some(t), Some("phx_reply")) if t == state && v["ref"] == "1" => {
                println!(
                    "{} realtime joined state: {}",
                    now_ms(),
                    v["payload"]["status"]
                );
                n += 1;
                send(
                    &mut ws,
                    json!({"topic": state, "event": "broadcast", "payload": {"type": "broadcast", "event": "request_state", "payload": {"channel_id": channel_id}}, "ref": n.to_string(), "join_ref": "1"}),
                );
            }
            (Some(t), Some("phx_reply")) if t == table && v["ref"] == "2" => {
                println!(
                    "{} realtime joined table: {}",
                    now_ms(),
                    v["payload"]["status"]
                );
            }
            (_, Some("broadcast")) if v["payload"]["event"] == "state" => {
                let p = &v["payload"]["payload"];
                let seq = p["seq"].as_i64().unwrap_or(0);
                if seq <= last_seq {
                    continue;
                }
                last_seq = seq;
                println!(
                    "{} realtime state seq+{}ms {} :: {}",
                    now_ms(),
                    now_ms() - seq,
                    lag(&p["decks"]),
                    summary(&p["decks"])
                );
            }
            (_, Some("postgres_changes")) => {
                let d = &v["payload"]["data"];
                println!(
                    "{} realtime table {} {}",
                    now_ms(),
                    d["type"],
                    lag(&d["record"]["decks"])
                );
            }
            (_, Some("phx_reply" | "presence_state" | "system")) => {}
            (t, e) => println!("{} realtime other {t:?} {e:?}", now_ms()),
        }
    }
}

fn poll(channel_id: String) {
    let url = format!("https://{HOST}/rest/v1/broadcast?select=decks&channel_id=eq.{channel_id}");
    let mut last = String::new();
    loop {
        let body = ureq::get(&url)
            .header("apikey", KEY)
            .call()
            .and_then(|mut r| r.body_mut().read_to_string());
        if let Ok(body) = body {
            if body != last {
                let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let decks = &v[0]["decks"];
                if decks.is_null() {
                    println!("{} db row gone", now_ms());
                } else {
                    println!("{} db row {} :: {}", now_ms(), lag(decks), summary(decks));
                }
                last = body;
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
}

fn main() {
    let channel_id = std::env::args().nth(1).expect("channel id");
    let id = channel_id.clone();
    thread::spawn(move || poll(id));
    realtime(channel_id);
}
