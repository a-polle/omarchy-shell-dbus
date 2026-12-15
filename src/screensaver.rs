use std::collections::HashMap;
use std::env;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{SystemTime, UNIX_EPOCH};

use async_io::Async;
use futures_lite::{future, StreamExt};
use serde::Serialize;
use zbus::fdo::{self, RequestNameFlags};
use zbus::message::Header;
use zbus::names::BusName;
use zbus::{interface, Connection, MatchRule, MessageStream};

const NAME: &str = "org.freedesktop.ScreenSaver";
const PATHS: [&str; 2] = ["/org/freedesktop/ScreenSaver", "/ScreenSaver"];
const MAX_INHIBITORS: usize = 256;
const MAX_TEXT: usize = 4096;
const NO_SESSION_BUS_EXIT: i32 = 78;

#[derive(Clone)]
struct Inhibitor {
    app: String,
    reason: String,
    owner: String,
    order: u64,
}

#[derive(Serialize)]
struct OutInhibitor<'a> {
    app: &'a str,
    reason: &'a str,
}

#[derive(Serialize)]
struct Payload<'a> {
    inhibitors: Vec<OutInhibitor<'a>>,
}

struct State {
    inhibitors: HashMap<u32, Inhibitor>,
    next_cookie: u32,
    next_order: u64,
    name_owned: bool,
}

impl State {
    fn new() -> Self {
        // Random nonzero start keeps stale cookies from before a restart from
        // colliding with new ones, and avoids 0 (which xdg-desktop-portal-gtk
        // skips on UnInhibit).
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
            .unwrap_or(1)
            ^ std::process::id();
        let next_cookie = (seed & 0x7FFF_FFFF).max(1);
        Self {
            inhibitors: HashMap::new(),
            next_cookie,
            next_order: 0,
            name_owned: false,
        }
    }

    fn allocate_cookie(&mut self) -> u32 {
        while self.next_cookie == 0 || self.inhibitors.contains_key(&self.next_cookie) {
            self.next_cookie = (self.next_cookie % u32::MAX) + 1;
        }
        let cookie = self.next_cookie;
        self.next_cookie = (self.next_cookie % u32::MAX) + 1;
        cookie
    }

    fn format_payload(&self) -> String {
        let mut items: Vec<&Inhibitor> = self.inhibitors.values().collect();
        items.sort_by_key(|item| item.order);
        let payload = Payload {
            inhibitors: items
                .into_iter()
                .map(|i| OutInhibitor {
                    app: &i.app,
                    reason: &i.reason,
                })
                .collect(),
        };
        serde_json::to_string(&payload).expect("serialize inhibitors")
    }
}

struct Shared {
    state: Mutex<State>,
    shutdown: AtomicBool,
    shutdown_tx: Mutex<Option<async_channel::Sender<()>>>,
}

impl Shared {
    fn trigger_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(tx) = self.shutdown_tx.lock().unwrap().take() {
            let _ = tx.try_send(());
        }
    }

    fn publish_line(&self, line: &str) -> bool {
        let stdout = io::stdout();
        let mut handle = stdout.lock();
        if writeln!(handle, "{line}").is_err() || handle.flush().is_err() {
            self.trigger_shutdown();
            return false;
        }
        true
    }
}

#[derive(Clone)]
struct ScreenSaverIface {
    shared: Arc<Shared>,
}

#[interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaverIface {
    fn inhibit(
        &self,
        #[zbus(header)] header: Header<'_>,
        application_name: &str,
        reason_for_inhibit: &str,
    ) -> fdo::Result<u32> {
        let sender = header
            .sender()
            .map(|s| s.as_str().to_string())
            .unwrap_or_default();

        let (cookie, line) = {
            let mut st = self.shared.state.lock().unwrap();
            if st.inhibitors.len() >= MAX_INHIBITORS {
                return Err(fdo::Error::LimitsExceeded(
                    "too many outstanding inhibits".to_string(),
                ));
            }
            let cookie = st.allocate_cookie();
            let order = st.next_order;
            st.next_order += 1;
            let app: String = application_name.chars().take(MAX_TEXT).collect();
            let reason: String = reason_for_inhibit.chars().take(MAX_TEXT).collect();
            st.inhibitors.insert(
                cookie,
                Inhibitor {
                    app,
                    reason,
                    owner: sender,
                    order,
                },
            );
            (cookie, st.format_payload())
        };

        if !self.shared.publish_line(&line) {
            self.shared.state.lock().unwrap().inhibitors.remove(&cookie);
            return Err(fdo::Error::Failed("idle service disconnected".to_string()));
        }
        Ok(cookie)
    }

    fn un_inhibit(&self, #[zbus(header)] header: Header<'_>, cookie: u32) {
        let sender = header
            .sender()
            .map(|s| s.as_str().to_string())
            .unwrap_or_default();

        let line = {
            let mut st = self.shared.state.lock().unwrap();
            let owned = st
                .inhibitors
                .get(&cookie)
                .is_some_and(|item| item.owner == sender);
            if !owned {
                return;
            }
            st.inhibitors.remove(&cookie);
            st.format_payload()
        };

        self.shared.publish_line(&line);
    }
}

fn ignore_sigpipe() {
    // Handle broken stdout pipe cleanly as EPIPE instead of dying immediately,
    // so Inhibit can return an explicit D-Bus error before exit.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

async fn watch_stdin_eof(shared: Arc<Shared>) {
    let raw_fd = io::stdin().as_raw_fd();
    // Duplicate stdin fd so Async owns a dedicated descriptor without closing fd 0 prematurely.
    let dup_fd = unsafe { libc::dup(raw_fd) };
    if dup_fd < 0 {
        shared.trigger_shutdown();
        return;
    }
    let file = unsafe { std::os::fd::FromRawFd::from_raw_fd(dup_fd) };
    let Ok(async_stdin) = Async::<std::fs::File>::new(file) else {
        shared.trigger_shutdown();
        return;
    };

    let mut buf = [0u8; 4096];
    loop {
        if async_stdin.readable().await.is_err() {
            break;
        }
        let n = unsafe {
            libc::read(
                async_stdin.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if n == 0 {
            break;
        }
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
    shared.trigger_shutdown();
}

async fn watch_bus_signals(conn: Connection, shared: Arc<Shared>) {
    let mut stream = MessageStream::from(&conn);
    while let Some(msg_res) = stream.next().await {
        let Ok(msg) = msg_res else {
            break;
        };
        let hdr = msg.header();
        if hdr.message_type() != zbus::message::Type::Signal {
            continue;
        }
        let Some(member) = hdr.member() else {
            continue;
        };
        match member.as_str() {
            "NameOwnerChanged" => {
                let Ok((name, old_owner, new_owner)) =
                    msg.body().deserialize::<(String, String, String)>()
                else {
                    continue;
                };
                if name != old_owner || !new_owner.is_empty() {
                    continue;
                }
                let maybe_line = {
                    let mut st = shared.state.lock().unwrap();
                    let before = st.inhibitors.len();
                    st.inhibitors.retain(|_, v| v.owner != old_owner);
                    if st.inhibitors.len() != before {
                        Some(st.format_payload())
                    } else {
                        None
                    }
                };
                if let Some(line) = maybe_line {
                    shared.publish_line(&line);
                }
            }
            "NameAcquired" => {
                if let Ok(name) = msg.body().deserialize::<String>() {
                    if name == NAME {
                        shared.state.lock().unwrap().name_owned = true;
                    }
                }
            }
            "NameLost" => {
                if let Ok(name) = msg.body().deserialize::<String>() {
                    if name == NAME {
                        let maybe_line = {
                            let mut st = shared.state.lock().unwrap();
                            if st.name_owned {
                                st.name_owned = false;
                                if !st.inhibitors.is_empty() {
                                    st.inhibitors.clear();
                                    Some(st.format_payload())
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        };
                        if let Some(line) = maybe_line {
                            shared.publish_line(&line);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

async fn run_async() -> i32 {
    ignore_sigpipe();

    // Match GLib's Gio.bus_get_sync(SESSION): an explicitly empty
    // DBUS_SESSION_BUS_ADDRESS means no session bus is available.
    if env::var("DBUS_SESSION_BUS_ADDRESS").is_ok_and(|v| v.is_empty()) {
        return NO_SESSION_BUS_EXIT;
    }

    let conn = match Connection::session().await {
        Ok(c) => c,
        Err(_) => return NO_SESSION_BUS_EXIT,
    };

    let (shutdown_tx, shutdown_rx) = async_channel::bounded::<()>(1);
    let shared = Arc::new(Shared {
        state: Mutex::new(State::new()),
        shutdown: AtomicBool::new(false),
        shutdown_tx: Mutex::new(Some(shutdown_tx)),
    });

    let iface = ScreenSaverIface {
        shared: Arc::clone(&shared),
    };
    for path in PATHS {
        if conn.object_server().at(path, iface.clone()).await.is_err() {
            return 1;
        }
    }

    let dbus = match fdo::DBusProxy::new(&conn).await {
        Ok(p) => p,
        Err(_) => return NO_SESSION_BUS_EXIT,
    };

    // Subscribe to NameOwnerChanged so client disconnects drop inhibits.
    if let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .and_then(|b| b.interface("org.freedesktop.DBus"))
        .and_then(|b| b.member("NameOwnerChanged"))
        .and_then(|b| b.path("/org/freedesktop/DBus"))
    {
        let _ = dbus.add_match_rule(rule.build()).await;
    }

    // Request name without DO_NOT_QUEUE so a restarting shell queues cleanly.
    let bus_name = BusName::try_from(NAME).expect("valid bus name");
    let flags: enumflags2::BitFlags<RequestNameFlags> = enumflags2::BitFlags::empty();
    if let Ok(reply) = dbus.request_name(bus_name.try_into().unwrap(), flags).await {
        if matches!(
            reply,
            fdo::RequestNameReply::PrimaryOwner | fdo::RequestNameReply::AlreadyOwner
        ) {
            shared.state.lock().unwrap().name_owned = true;
        }
    }

    let initial = shared.state.lock().unwrap().format_payload();
    if !shared.publish_line(&initial) {
        return 0;
    }

    let stdin_fut = watch_stdin_eof(Arc::clone(&shared));
    let signal_fut = watch_bus_signals(conn.clone(), Arc::clone(&shared));
    let shutdown_fut = async {
        let _ = shutdown_rx.recv().await;
        // Let any in-flight D-Bus error reply flush before closing the bus.
        async_io::Timer::after(std::time::Duration::from_millis(20)).await;
    };

    let run_loops = async {
        future::zip(stdin_fut, signal_fut).await;
    };
    future::race(shutdown_fut, run_loops).await;
    0
}

pub fn run() -> i32 {
    future::block_on(run_async())
}
