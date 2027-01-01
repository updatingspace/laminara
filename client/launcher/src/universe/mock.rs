//! A stand-in for the UpdSpace services on a loopback port. Compiled for tests
//! and for the demonstration build only. Every name and number is invented.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};

use super::skin;

const LIFETIME: Duration = Duration::from_secs(180);
pub const PEOPLE: [&str; 2] = ["Lumi", "Rowan"];

/// `UNIVERSE_DEMO_NAMES=First,Second` tries the layout with other nicknames.
fn nickname(person: usize) -> String {
    std::env::var("UNIVERSE_DEMO_NAMES")
        .ok()
        .and_then(|names| Some(names.split(',').nth(person)?.trim().to_string()))
        .unwrap_or_else(|| PEOPLE[person].into())
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct Reply {
    status: u16,
    kind: &'static str,
    body: Vec<u8>,
}

impl Reply {
    fn json(value: Value) -> Self {
        Reply {
            status: 200,
            kind: "application/json",
            body: value.to_string().into_bytes(),
        }
    }

    fn empty(status: u16) -> Self {
        Reply {
            status,
            kind: "text/plain",
            body: Vec::new(),
        }
    }
}

fn read(stream: &TcpStream) -> Option<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut words = line.split_whitespace();
    let (method, path) = (words.next()?.to_string(), words.next()?.to_string());
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim().split_once(':') else {
            break;
        };
        headers.insert(name.to_lowercase(), value.trim().to_string());
    }
    let length = headers
        .get("content-length")
        .and_then(|length| length.parse().ok())
        .unwrap_or(0)
        .min(4 << 20);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        headers,
        body,
    })
}

fn serve(answer: impl Fn(Request) -> Reply + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("a loopback port");
    let address = format!("http://{}/", listener.local_addr().expect("an address"));
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let answer = answer.clone();
            std::thread::spawn(move || {
                let Some(request) = read(&stream) else { return };
                let reply = answer(request);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {} Reply\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
                     Cache-Control: no-store\r\nReferrer-Policy: same-origin\r\n\
                     X-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
                    reply.status,
                    reply.kind,
                    reply.body.len()
                );
                let _ = stream.write_all(&reply.body);
            });
        }
    });
    address
}

/// Scripted session API for launcher tests using a real loopback connection.
#[cfg(test)]
pub fn session_api(
    answer: impl Fn(&str, &HashMap<String, String>, &[u8]) -> (u16, Vec<u8>) + Send + Sync + 'static,
) -> String {
    serve(move |request| {
        assert_eq!(request.method, "POST");
        let (status, body) = answer(&request.path, &request.headers, &request.body);
        Reply {
            status,
            kind: "application/json",
            body,
        }
    })
}

/// Static files, for the album.
#[cfg(test)]
pub struct Files {
    pub address: String,
    content: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

#[cfg(test)]
impl Files {
    pub fn start(files: Vec<(String, Vec<u8>)>) -> Self {
        let content = Arc::new(Mutex::new(files.into_iter().collect::<HashMap<_, _>>()));
        let shared = content.clone();
        let address = serve(move |request| match lock(&shared).get(&request.path) {
            Some(body) => Reply {
                status: 200,
                kind: "application/octet-stream",
                body: body.clone(),
            },
            None => Reply::empty(404),
        });
        Files { address, content }
    }

    pub fn replace(&self, files: Vec<(String, Vec<u8>)>) {
        *lock(&self.content) = files.into_iter().collect();
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, PartialEq)]
enum Decision {
    Waiting,
    Denied,
    Cancelled,
    Approved(usize),
    Spent,
}

struct Attempt {
    page: String,
    code: String,
    started: Instant,
    decision: Decision,
}

struct Player {
    png: Vec<u8>,
    slim: bool,
    revision: u64,
}

#[derive(Default)]
struct World {
    attempts: HashMap<String, Attempt>,
    /// Access token to person.
    sessions: HashMap<String, usize>,
    players: Vec<Player>,
    counter: u64,
    notice: bool,
    down: bool,
    /// Person and project taken away.
    revoked: Vec<(usize, String)>,
    launches: Vec<String>,
}

#[derive(Clone)]
pub struct Service {
    pub address: String,
    world: Arc<Mutex<World>>,
}

impl Service {
    pub fn start() -> Self {
        let world = Arc::new(Mutex::new(World {
            players: (0..PEOPLE.len())
                .map(|person| Player {
                    png: skin::encode(&skin::stand_in(person == 1)).expect("a picture"),
                    slim: person == 1,
                    revision: 0,
                })
                .collect(),
            ..World::default()
        }));
        let shared = world.clone();
        let own = Arc::new(Mutex::new(String::new()));
        let address = {
            let own = own.clone();
            serve(move |request| {
                let address = lock(&own).clone();
                answer(&mut lock(&shared), &address, request)
            })
        };
        *lock(&own) = address.clone();
        Service { address, world }
    }

    pub fn show_notice(&self, shown: bool) {
        lock(&self.world).notice = shown;
    }

    pub fn go_down(&self, down: bool) {
        lock(&self.world).down = down;
    }

    pub fn revoke_project(&self, person: usize, project: &str) {
        lock(&self.world).revoked.push((person, project.into()));
    }

    #[cfg(test)]
    pub fn launches(&self) -> Vec<String> {
        lock(&self.world).launches.clone()
    }

    #[cfg(test)]
    pub fn expire(&self) {
        for attempt in lock(&self.world).attempts.values_mut() {
            attempt.started = Instant::now()
                .checked_sub(LIFETIME)
                .unwrap_or(attempt.started);
        }
    }

    /// Answers the newest waiting request as its confirmation page would.
    pub fn decide(&self, person: Option<usize>) -> bool {
        let mut world = lock(&self.world);
        let newest = world
            .attempts
            .values_mut()
            .filter(|attempt| attempt.decision == Decision::Waiting)
            .max_by_key(|attempt| attempt.started);
        match newest {
            Some(attempt) => {
                attempt.decision = person.map_or(Decision::Denied, Decision::Approved);
                true
            }
            None => false,
        }
    }
}

impl World {
    fn token(&mut self) -> String {
        self.counter += 1;
        // Unique across launches so that a stale token never matches.
        format!(
            "demo-{}-{}-{}",
            std::process::id(),
            self.counter,
            chrono::Utc::now().timestamp_micros()
        )
    }

    fn projects(&self, person: usize) -> Vec<Value> {
        let notice = self.notice.then(|| {
            json!({
                "title": "Техработы",
                "when": "27 января, 04:00–10:00",
                "message": "Во время работ сервер будет недоступен. Пожалуйста, выйди из мира до 04:00.",
                "note": "Время местное · Пример объявления",
            })
        });
        let mut all = vec![json!({
            "id": "aef", "name": "SMP AEF", "build": "4.5-test1",
            "title": "Allgumers Epic Family", "destination": "AEF",
            "description": "Совместное выживание",
            "about": "Общий мир выживания. Здесь вместе строят, исследуют окрестности и снимают кадры для альбома. Карту, шейдеры и анимации можно настроить перед игрой.",
            "memory": [4, 5, 6, 8], "online": 24, "announcement": notice,
        })];
        if person == 1 {
            all.push(json!({
                "id": "vanilla", "name": "Vanilla", "title": "Vanilla",
                "destination": "Vanilla", "description": "Классическое выживание",
                "about": "Выживание с базовыми возможностями игры. Графику можно настроить в самой игре.",
                "memory": [2], "online": 8,
            }));
            all.push(json!({
                "id": "dev", "name": "AEF Dev", "title": "AEF Dev · тестовая сборка",
                "destination": "AEF Dev", "description": "Тестовый мир",
                "about": "Здесь проверяют изменения перед обновлением общего мира. Прогресс хранится отдельно от SMP AEF.",
                "memory": [4, 5, 6, 8],
            }));
        }
        all.retain(|project| {
            !self
                .revoked
                .iter()
                .any(|(who, id)| *who == person && project["id"] == id.as_str())
        });
        all
    }

    fn player(&self, address: &str, person: usize) -> Value {
        let player = &self.players[person];
        let link = (person == 1).then(|| {
            json!({
                "nickname": nickname(1),
                "skin_url": format!("{address}skins/licensed.png"),
                "slim": true,
            })
        });
        json!({
            "nickname": nickname(person),
            "device_label": "19ce40",
            "login_label": "06ab19",
            "skin_url": format!("{address}skins/{person}-{}.png", player.revision),
            "slim": player.slim,
            "linked_minecraft": link,
            "revision": player.revision,
        })
    }
}

fn answer(world: &mut World, address: &str, request: Request) -> Reply {
    if world.down {
        return Reply::empty(503);
    }
    let path = request.path.split('?').next().unwrap_or_default();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let sent: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    match (request.method.as_str(), parts.as_slice()) {
        ("POST", ["v1", "device-sessions"]) => {
            let (secret, page) = (world.token(), world.token());
            let mixed = secret.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
                (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
            });
            let code = format!("{:04X} {:04X}", mixed >> 16, mixed & 0xffff);
            let reply = json!({
                "device_code": secret, "verification_uri": format!("{address}approve/{page}"),
                "comparison_code": code, "expires_in": LIFETIME.as_secs(), "interval": 1,
            });
            world.attempts.insert(
                secret,
                Attempt {
                    page,
                    code,
                    started: Instant::now(),
                    decision: Decision::Waiting,
                },
            );
            Reply::json(reply)
        }
        ("POST", ["v1", "device-sessions", action]) => {
            let secret = sent["device_code"].as_str().unwrap_or_default().to_string();
            let token = world.token();
            let Some(attempt) = world.attempts.get_mut(&secret) else {
                return Reply::json(json!({"status": "expired"}));
            };
            if *action == "cancel" {
                attempt.decision = Decision::Cancelled;
                return Reply::empty(204);
            }
            if attempt.started.elapsed() >= LIFETIME {
                return Reply::json(json!({"status": "expired"}));
            }
            match attempt.decision {
                Decision::Waiting => Reply::json(json!({"status": "pending"})),
                Decision::Denied => Reply::json(json!({"status": "denied"})),
                Decision::Cancelled => Reply::json(json!({"status": "cancelled"})),
                Decision::Spent => Reply::json(json!({"status": "expired"})),
                Decision::Approved(person) => {
                    // The right to collect a session is used once.
                    attempt.decision = Decision::Spent;
                    login(world, token, person)
                }
            }
        }
        ("GET", ["approve", page]) => match world.attempts.values().find(|a| a.page == **page) {
            Some(attempt) => Reply {
                status: 200,
                kind: "text/html; charset=utf-8",
                body: approval(attempt).into_bytes(),
            },
            None => Reply::empty(404),
        },
        ("POST", ["approve", page]) => {
            // The page must have been opened from this very address.
            let origin = request.headers.get("origin").map(String::as_str);
            if origin.is_some_and(|origin| origin != address.trim_end_matches('/')) {
                return Reply::empty(403);
            }
            let form = String::from_utf8_lossy(&request.body).into_owned();
            let Some(attempt) = world.attempts.values_mut().find(|a| a.page == **page) else {
                return Reply::empty(404);
            };
            if attempt.decision == Decision::Waiting {
                attempt.decision = match form.as_str() {
                    "who=0" => Decision::Approved(0),
                    "who=1" => Decision::Approved(1),
                    _ => Decision::Denied,
                };
            }
            Reply {
                status: 200,
                kind: "text/html; charset=utf-8",
                body: approval(attempt).into_bytes(),
            }
        }
        ("GET", ["skins", "licensed.png"]) => Reply {
            status: 200,
            kind: "image/png",
            body: skin::encode(&skin::stand_in(true)).unwrap_or_default(),
        },
        ("GET", ["skins", name]) => {
            let person = usize::from(name.starts_with('1'));
            Reply {
                status: 200,
                kind: "image/png",
                body: world.players[person].png.clone(),
            }
        }
        _ => member(world, address, &request, &parts, &sent),
    }
}

fn character_id(person: usize) -> String {
    format!("00000000-0000-3000-8000-00000000000{person}")
}

fn login(world: &mut World, token: String, person: usize) -> Reply {
    world.sessions.insert(token.clone(), person);
    Reply::json(json!({"status": "approved", "session": {
        "account": {
            "owner_id": "11111111111111111111111111111111",
            "uuid": character_id(person),
            "nickname": nickname(person),
            "active_uuids": (0..PEOPLE.len()).map(character_id).collect::<Vec<_>>(),
        },
        "launcher": {
            "access": token, "refresh": format!("{token}-r"),
            "expires_at_unix_ms": 4_102_444_800_000_i64,
        },
        "game": {"access_token": format!("{token}-g"), "client_token": "demo"},
    }}))
}

fn member(
    world: &mut World,
    address: &str,
    request: &Request,
    parts: &[&str],
    sent: &Value,
) -> Reply {
    let token = request
        .headers
        .get("authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_string();
    let Some(&person) = world.sessions.get(&token) else {
        return Reply::empty(401);
    };
    match (request.method.as_str(), parts) {
        ("POST", ["v1", "session", "revoke"]) => {
            world.sessions.remove(&token);
            Reply::empty(204)
        }
        ("GET", ["v1", "me", "projects"]) => {
            Reply::json(json!({"projects": world.projects(person)}))
        }
        ("POST", ["v1", "me", "switch"]) => {
            let Some(target) = (0..PEOPLE.len())
                .find(|&index| sent["character_uuid"] == character_id(index))
            else {
                return Reply::empty(403);
            };
            let next = world.token();
            login(world, next, target)
        }
        ("POST", ["v1", "me", "player"]) => {
            let mut profile = world.player(address, person);
            profile["characters"] = Value::Array((0..PEOPLE.len())
                .map(|index| json!({"uuid":character_id(index),"nickname":nickname(index)}))
                .collect());
            Reply::json(profile)
        }
        ("GET", ["v1", "me", "player"]) => Reply::json(world.player(address, person)),
        ("PUT", ["v1", "me", "skin"]) => {
            let revision = world.players[person].revision;
            if request.headers.get("if-match") != Some(&format!("\"{revision}\"")) {
                return Reply::empty(412);
            }
            let png = sent["png"]
                .as_str()
                .and_then(|text| base64::engine::general_purpose::STANDARD.decode(text).ok())
                .and_then(|bytes| skin::encode(&skin::decode(&bytes)?));
            let Some(png) = png else {
                return Reply::empty(422);
            };
            world.players[person] = Player {
                png,
                slim: sent["slim"].as_bool().unwrap_or(false),
                revision: revision + 1,
            };
            Reply::json(world.player(address, person))
        }
        ("GET", ["v1", "projects", project, "activity"]) => match (*project, person) {
            ("aef", 0) => Reply::json(json!({
                "minutes": 7600, "distance_km": 284, "achievements": 47,
                "last_seven_days_minutes": [35, 0, 85, 40, 0, 132, 88],
            })),
            ("aef", _) => Reply::json(json!({
                "minutes": 2685, "distance_km": 96, "achievements": 22,
                "last_seven_days_minutes": [0, 65, 15, 0, 45, 20, 80],
            })),
            _ => Reply::empty(204),
        },
        ("POST", ["v1", "projects", project, "launch"]) => {
            let allowed = world
                .projects(person)
                .iter()
                .any(|known| known["id"] == **project);
            if !allowed {
                return Reply::empty(403);
            }
            world.launches.push(project.to_string());
            Reply::empty(204)
        }
        _ => Reply::empty(404),
    }
}

fn approval(attempt: &Attempt) -> String {
    let body = if attempt.decision == Decision::Waiting && attempt.started.elapsed() < LIFETIME {
        format!(
            "<output>{}</output><p>Сверь код с лаунчером. Лаунчер получит игровой ник, скин и список доступных миров.</p>\
             <form method=post><label for=who>Демонстрационный профиль</label>\
             <select id=who name=who><option value=0>Lumi</option><option value=1>Rowan</option></select>\
             <button class=main>Код совпадает, разрешить вход</button></form>\
             <form method=post><button name=deny value=1>Отклонить</button></form>",
            attempt.code
        )
    } else {
        let text = match attempt.decision {
            Decision::Approved(_) | Decision::Spent => {
                "Вход подтверждён. Вернись в лаунчер на компьютере."
            }
            Decision::Denied => "Запрос отклонён. Вход не выполнен.",
            _ => "Запрос больше не действует. Начни вход заново в лаунчере.",
        };
        format!("<p role=status>{text}</p>")
    };
    format!(
        "<!doctype html><html lang=ru><meta charset=utf-8><meta name=viewport content='width=device-width'>\
         <title>Подтверждение входа · Демо</title><style>\
         body{{background:radial-gradient(ellipse at 30% 0,#35273f,transparent 58%),#12121c;color:#fff8e9;display:grid;place-items:center;min-height:100vh;margin:0;font:16px/1.5 system-ui}}\
         main{{max-width:420px;padding:32px}}h1{{font:400 42px/1.1 Georgia,serif}}p,label,small{{color:#d7cfdf}}\
         output{{display:block;color:#ffda91;font:600 36px ui-monospace,monospace}}\
         select,button{{font:inherit;width:100%;padding:13px;border-radius:14px;margin:8px 0;border:1px solid #fff3;background:#24212e;color:inherit}}\
         .main{{background:#ffda91;color:#271a25;font-weight:650}}</style>\
         <main><b style=color:#ffda91>UpdSpace ID · Демо</b><h1>Вход в Updating Universe</h1>{body}\
         <small>Это демонстрация. Настоящие данные аккаунта не используются.</small></main></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use laminara_core::identity::{
        DeviceResult, IdentityClient, IdentityError, LoginIntent, SkinOrigin,
    };

    #[tokio::test]
    async fn only_add_character_sends_bearer_and_legacy_requests_still_work() {
        const ID: &str = "0123456789abcdef0123456789abcdef";
        let received = Arc::new(Mutex::new(Vec::new()));
        let capture = received.clone();
        let address = serve(move |request| {
            assert_eq!(request.path, "/v1/device-sessions");
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let bearer = request.headers.get("authorization").cloned();
            lock(&capture).push((body, bearer));
            Reply::empty(401)
        });
        let client = IdentityClient::new(&address).unwrap();
        assert!(client.begin(LoginIntent::SignIn).await.is_err());
        assert!(client.begin_on_installation(ID, None).await.is_err());
        assert!(matches!(
            client.begin_on_installation(ID, Some("current")).await,
            Err(IdentityError::LoginRequired)
        ));
        assert!(client.begin_on_installation("bad", None).await.is_err());
        assert!(client.begin_on_installation(ID, Some("")).await.is_err());
        assert_eq!(
            *lock(&received),
            vec![
                (json!({"intent": "sign_in"}), None),
                (json!({"intent": "sign_in", "installation_id": ID}), None),
                (
                    json!({"intent": "add_account", "installation_id": ID}),
                    Some("Bearer current".into())
                ),
            ]
        );
    }

    #[tokio::test]
    async fn owner_login_falls_back_only_when_the_intent_is_unsupported() {
        let id = "0123456789abcdef0123456789abcdef";
        for status in [400, 503] {
            let received = Arc::new(Mutex::new(Vec::new()));
            let capture = received.clone();
            let address = serve(move |request| {
                assert_eq!(request.path, "/v1/device-sessions");
                assert!(!request.headers.contains_key("authorization"));
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(body["installation_id"], id);
                lock(&capture).push(body["intent"].as_str().unwrap().to_owned());
                Reply::empty(status)
            });
            let client = IdentityClient::new(&address).unwrap();
            assert!(client.begin_owner_login(id).await.is_err());
            if status == 400 {
                assert_eq!(*lock(&received), ["owner", "sign_in"]);
            } else {
                assert_eq!(*lock(&received), ["owner"]);
            }
        }
    }

    #[tokio::test]
    async fn identify_saved_player_and_fall_back_only_on_compatible_errors() {
        const ID: &str = "0123456789abcdef0123456789abcdef";
        for status in [200, 404, 405, 409, 401] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let capture = calls.clone();
            let address = serve(move |request| {
                assert_eq!(request.path, "/v1/me/player");
                assert_eq!(request.headers["authorization"], "Bearer current");
                lock(&capture).push(request.method.clone());
                if request.method == "POST" {
                    assert_eq!(
                        serde_json::from_slice::<Value>(&request.body).unwrap(),
                        json!({"installation_id": ID, "platform": std::env::consts::OS, "version":"2.7.8"})
                    );
                    if status != 200 {
                        return Reply::empty(status);
                    }
                    return Reply::json(
                        json!({"nickname":"Rowan","device_label":"abcdef","login_label":"123456"}),
                    );
                }
                Reply::json(json!({"nickname":"Rowan"}))
            });
            let client = IdentityClient::new(&address).unwrap();
            let result = client.player_on_installation("current", ID, "2.7.8").await;
            match status {
                200 => {
                    let profile = result.unwrap();
                    assert_eq!(profile.device_hint(), Some("abcdef"));
                    assert_eq!(profile.login_hint(), Some("123456"));
                    assert_eq!(*lock(&calls), ["POST"]);
                }
                401 => {
                    assert!(matches!(result, Err(IdentityError::LoginRequired)));
                    assert_eq!(*lock(&calls), ["POST"]);
                }
                _ => {
                    assert_eq!(result.unwrap().login_hint(), None);
                    assert_eq!(*lock(&calls), ["POST", "GET"]);
                }
            }
        }
    }

    #[tokio::test]
    async fn add_character_does_not_follow_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client =
            IdentityClient::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let destination = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = destination.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert!(read(&stream).is_some());
            write!(stream, "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target}/receive\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        assert!(
            client
                .begin_on_installation("0123456789abcdef0123456789abcdef", Some("current"))
                .await
                .is_err()
        );
        server.join().unwrap();
        destination.set_nonblocking(true).unwrap();
        assert_eq!(
            destination.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    async fn sign_in(service: &Service, client: &IdentityClient, person: usize) -> String {
        let attempt = client.begin(LoginIntent::SignIn).await.unwrap();
        assert!(matches!(
            client.result(&attempt.device_code).await.unwrap(),
            DeviceResult::Pending
        ));
        assert!(service.decide(Some(person)));
        match client.result(&attempt.device_code).await.unwrap() {
            DeviceResult::Approved { session } => {
                assert_eq!(session.account.nickname, PEOPLE[person]);
                session.launcher.access
            }
            _ => panic!("expected an approval"),
        }
    }

    #[tokio::test]
    async fn a_session_is_handed_out_once() {
        let service = Service::start();
        let client = IdentityClient::new(&service.address).unwrap();
        let attempt = client.begin(LoginIntent::SignIn).await.unwrap();
        service.decide(Some(0));
        let (a, b) = tokio::join!(
            client.result(&attempt.device_code),
            client.result(&attempt.device_code)
        );
        let approved = [a, b]
            .into_iter()
            .filter(|reply| matches!(reply, Ok(DeviceResult::Approved { .. })))
            .count();
        assert_eq!(approved, 1);
    }

    #[tokio::test]
    async fn refusal_cancellation_and_expiry_are_told_apart() {
        let service = Service::start();
        let client = IdentityClient::new(&service.address).unwrap();
        let denied = client.begin(LoginIntent::SignIn).await.unwrap();
        service.decide(None);
        let cancelled = client.begin(LoginIntent::AddAccount).await.unwrap();
        client.cancel(&cancelled.device_code).await.unwrap();
        assert!(matches!(
            client.result(&denied.device_code).await.unwrap(),
            DeviceResult::Denied
        ));
        assert!(matches!(
            client.result(&cancelled.device_code).await.unwrap(),
            DeviceResult::Cancelled
        ));
        let late = client.begin(LoginIntent::SignIn).await.unwrap();
        service.expire();
        assert!(matches!(
            client.result(&late.device_code).await.unwrap(),
            DeviceResult::Expired
        ));
    }

    #[tokio::test]
    async fn each_account_sees_its_own_worlds_and_a_revoked_one_does_not_start() {
        let service = Service::start();
        let client = IdentityClient::new(&service.address).unwrap();
        let lumi = sign_in(&service, &client, 0).await;
        let rowan = sign_in(&service, &client, 1).await;
        assert_eq!(client.projects(&lumi).await.unwrap().len(), 1);
        assert_eq!(client.projects(&rowan).await.unwrap().len(), 3);
        client.authorize_launch(&rowan, "vanilla").await.unwrap();
        assert_eq!(service.launches(), ["vanilla"]);
        service.revoke_project(1, "vanilla");
        assert_eq!(client.projects(&rowan).await.unwrap().len(), 2);
        assert_eq!(
            client.authorize_launch(&rowan, "vanilla").await,
            Err(IdentityError::AccessChanged)
        );
        // Ending one login leaves the other.
        client.revoke(&lumi).await.unwrap();
        assert_eq!(
            client.projects(&lumi).await,
            Err(IdentityError::LoginRequired)
        );
        assert!(client.projects(&rowan).await.is_ok());
    }

    #[tokio::test]
    async fn an_outdated_skin_edit_is_rejected() {
        let service = Service::start();
        let client = IdentityClient::new(&service.address).unwrap();
        let access = sign_in(&service, &client, 0).await;
        let png = skin::encode(&skin::stand_in(true)).unwrap();
        let saved = client
            .save_skin(&access, SkinOrigin::File, true, &png, 0)
            .await
            .unwrap();
        assert_eq!((saved.revision, saved.slim), (1, true));
        assert_eq!(
            client
                .save_skin(&access, SkinOrigin::File, true, &png, 0)
                .await,
            Err(IdentityError::Conflict)
        );
        let link = saved.skin_url.unwrap();
        let bytes = laminara_core::skins::from_service(&link).await.unwrap();
        assert!(skin::decode(&bytes).unwrap() == skin::stand_in(true));
    }

    #[tokio::test]
    async fn an_outage_is_never_mistaken_for_an_answer() {
        let service = Service::start();
        let client = IdentityClient::new(&service.address).unwrap();
        let access = sign_in(&service, &client, 0).await;
        service.go_down(true);
        assert!(matches!(
            client.projects(&access).await,
            Err(IdentityError::Unavailable(_))
        ));
        assert!(matches!(
            client.begin(LoginIntent::SignIn).await,
            Err(IdentityError::Unavailable(_))
        ));
        assert!(matches!(
            client.authorize_launch(&access, "aef").await,
            Err(IdentityError::Unavailable(_))
        ));
        service.go_down(false);
        assert_eq!(
            client
                .activity(&access, "aef")
                .await
                .unwrap()
                .unwrap()
                .achievements,
            47
        );
        assert!(client.activity(&access, "dev").await.unwrap().is_none());
    }
}
