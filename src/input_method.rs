use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use async_io::{Async, Timer};
use futures_lite::{future, StreamExt};
use serde::{Deserialize, Serialize};
use zbus::fdo;
use zbus::proxy::MethodFlags;
use zbus::{Connection, MatchRule, MessageStream, Proxy};

const BUS: &str = "org.fcitx.Fcitx5";
const PATH: &str = "/controller";
const INTERFACE: &str = "org.fcitx.Fcitx.Controller1";
const DBUS_TIMEOUT: Duration = Duration::from_millis(1000);

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
struct StateOutput {
    methods: Vec<String>,
    current: String,
    name: String,
    label: String,
    language: String,
}

#[derive(Debug, Clone, Deserialize)]
struct HyprDevices {
    #[serde(default)]
    keyboards: Vec<HyprKeyboard>,
}

#[derive(Debug, Clone, Deserialize)]
struct HyprKeyboard {
    #[serde(default)]
    name: String,
    #[serde(default)]
    layout: String,
    #[serde(default)]
    active_layout_index: usize,
}

type ImInfoTuple = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    bool,
    String,
    HashMap<String, zbus::zvariant::OwnedValue>,
);

type AvailableEntry = (String, String, String, String, String, String, bool);

async fn call_fcitx<B, R>(proxy: &Proxy<'_>, method: &str, body: &B) -> Result<R, String>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
    R: for<'de> zbus::zvariant::Type + serde::de::DeserializeOwned,
{
    let flags = enumflags2::BitFlags::from(MethodFlags::NoAutoStart);
    let fut = async {
        match proxy.call_with_flags::<_, _, R>(method, flags, body).await {
            Ok(Some(val)) => Ok(val),
            Ok(None) => Err(format!("empty reply for {method}")),
            Err(e) => Err(e.to_string()),
        }
    };
    let timeout = async {
        Timer::after(DBUS_TIMEOUT).await;
        Err("D-Bus call timed out".to_string())
    };
    future::race(fut, timeout).await
}

async fn current_info(proxy: &Proxy<'_>) -> Result<StateOutput, String> {
    let info: ImInfoTuple = call_fcitx(proxy, "CurrentInputMethodInfo", &()).await?;
    Ok(StateOutput {
        methods: Vec::new(),
        current: info.0,
        name: info.1,
        label: info.4,
        language: info.5,
    })
}

async fn group_methods(
    proxy: &Proxy<'_>,
    group: Option<String>,
) -> Result<(String, Vec<String>), String> {
    let group_name = match group {
        Some(g) => g,
        None => call_fcitx::<_, String>(proxy, "CurrentInputMethodGroup", &()).await?,
    };
    let (_layout, items): (String, Vec<(String, String)>) =
        call_fcitx(proxy, "InputMethodGroupInfo", &(group_name.as_str(),)).await?;
    let mut seen = HashSet::new();
    let mut methods = Vec::new();
    for (name, _) in items {
        if seen.insert(name.clone()) {
            methods.push(name);
        }
    }
    Ok((group_name, methods))
}

async fn snapshot(proxy: &Proxy<'_>) -> Result<(String, StateOutput), String> {
    let (group, methods) = group_methods(proxy, None).await?;
    let mut state = current_info(proxy).await?;
    state.methods = methods;
    Ok((group, state))
}

fn is_ignored_keyboard(name: &str) -> bool {
    name.starts_with("hl-virtual-keyboard")
        || name.starts_with("power-button")
        || name.starts_with("sleep-button")
        || name.starts_with("lid-switch")
        || name.starts_with("video-bus")
}

fn layout_keyboard(keyboards: &[HyprKeyboard]) -> Option<&HyprKeyboard> {
    let typed: Vec<&HyprKeyboard> = keyboards
        .iter()
        .filter(|kb| !is_ignored_keyboard(&kb.name))
        .filter(|kb| kb.layout.split(',').count() > 1)
        .collect();
    if typed.is_empty() {
        return None;
    }
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for kb in keyboards {
        *counts.entry(kb.layout.as_str()).or_insert(0) += 1;
    }
    let best_layout = typed
        .iter()
        .map(|kb| kb.layout.as_str())
        .max_by_key(|l| counts.get(l).copied().unwrap_or(0))?;
    typed
        .into_iter()
        .filter(|kb| kb.layout == best_layout)
        .max_by_key(|kb| kb.active_layout_index)
}

fn layout_switches(
    keyboards: &[HyprKeyboard],
    index: Option<usize>,
    step: isize,
) -> Vec<Vec<String>> {
    let Some(kb) = layout_keyboard(keyboards) else {
        return Vec::new();
    };
    let count = kb.layout.split(',').count() as isize;
    let following = match index {
        Some(idx) => idx,
        None => ((kb.active_layout_index as isize + step).rem_euclid(count)) as usize,
    };
    keyboards
        .iter()
        .filter(|item| item.layout == kb.layout && !item.name.is_empty())
        .map(|item| {
            vec![
                "hyprctl".to_string(),
                "switchxkblayout".to_string(),
                "--".to_string(),
                item.name.clone(),
                following.to_string(),
            ]
        })
        .collect()
}

fn cycle_choice(
    methods: &[String],
    current: &str,
    keyboards: &[HyprKeyboard],
    step: isize,
) -> Option<(String, Option<usize>)> {
    let primary = methods.iter().find(|m| m.starts_with("keyboard-"));
    let kb = layout_keyboard(keyboards);
    let (Some(kb), Some(primary)) = (kb, primary) else {
        if methods.len() > 1 {
            let pos = methods.iter().position(|m| m == current)?;
            let next = ((pos as isize + step).rem_euclid(methods.len() as isize)) as usize;
            return Some((methods[next].clone(), None));
        }
        return None;
    };

    let layout_count = kb.layout.split(',').count();
    let mut choices: Vec<(String, Option<usize>)> = Vec::new();
    for method in methods {
        if method == primary {
            for idx in 0..layout_count {
                choices.push((method.clone(), Some(idx)));
            }
        } else {
            choices.push((method.clone(), None));
        }
    }
    let effective = if current.is_empty() {
        primary.as_str()
    } else {
        current
    };
    let cur_idx = if effective == primary {
        Some(kb.active_layout_index)
    } else {
        None
    };
    let pos = choices
        .iter()
        .position(|(m, idx)| m == effective && *idx == cur_idx)?;
    let next = ((pos as isize + step).rem_euclid(choices.len() as isize)) as usize;
    Some(choices[next].clone())
}

struct Indicator {
    pending: String,
    last: String,
    entries: HashMap<String, AvailableEntry>,
    group: Option<String>,
    methods: Option<Vec<String>>,
    multi_group: Option<bool>,
}

impl Indicator {
    fn new() -> Self {
        Self {
            pending: String::new(),
            last: String::new(),
            entries: HashMap::new(),
            group: None,
            methods: None,
            multi_group: None,
        }
    }

    fn invalidate(&mut self) {
        self.group = None;
        self.methods = None;
        self.multi_group = None;
    }

    async fn read_state(
        &mut self,
        proxy: &Proxy<'_>,
        refresh_methods: bool,
    ) -> Result<StateOutput, String> {
        if refresh_methods || self.methods.is_none() {
            let (group, state) = snapshot(proxy).await?;
            self.group = Some(group);
            self.methods = Some(state.methods.clone());
            return Ok(state);
        }
        if self.multi_group == Some(true) {
            let group: String = call_fcitx(proxy, "CurrentInputMethodGroup", &()).await?;
            if self.group.as_deref() != Some(group.as_str()) {
                let (g, methods) = group_methods(proxy, Some(group)).await?;
                self.group = Some(g);
                self.methods = Some(methods);
            }
        }
        let cached = self.methods.clone().unwrap_or_default();
        let mut state = current_info(proxy).await?;
        state.methods = cached;
        if !state.current.is_empty() && !state.methods.iter().any(|m| m == &state.current) {
            let (group, fresh) = snapshot(proxy).await?;
            self.group = Some(group);
            self.methods = Some(fresh.methods.clone());
            return Ok(fresh);
        }
        Ok(state)
    }

    async fn refresh(
        &mut self,
        proxy: &Proxy<'_>,
        refresh_methods: bool,
    ) -> Result<StateOutput, String> {
        let mut state = self.read_state(proxy, refresh_methods).await?;
        if !self.pending.is_empty() && !state.methods.iter().any(|m| m == &self.pending) {
            self.pending.clear();
        }
        if !self.pending.is_empty() && !state.current.is_empty() {
            call_fcitx::<_, ()>(proxy, "SetCurrentIM", &(self.pending.as_str(),)).await?;
            state = self.read_state(proxy, refresh_methods).await?;
            if state.current == self.pending {
                self.pending.clear();
            }
        }
        if !state.current.is_empty() {
            self.last = state.current.clone();
        } else {
            let chosen = if !self.pending.is_empty() {
                self.pending.clone()
            } else if !self.last.is_empty() && state.methods.iter().any(|m| m == &self.last) {
                self.last.clone()
            } else {
                state.methods.first().cloned().unwrap_or_default()
            };
            if !chosen.is_empty() && !self.entries.contains_key(&chosen) {
                let avail: Vec<AvailableEntry> =
                    call_fcitx(proxy, "AvailableInputMethods", &()).await?;
                self.entries = avail.into_iter().map(|e| (e.0.clone(), e)).collect();
            }
            if let Some(entry) = self.entries.get(&chosen) {
                state.current = entry.0.clone();
                state.name = entry.1.clone();
                state.label = entry.4.clone();
                state.language = entry.5.clone();
            }
        }
        Ok(state)
    }

    async fn switchable(&mut self, proxy: &Proxy<'_>, methods: &[String]) -> Result<bool, String> {
        if self.multi_group.is_none() {
            let groups: Vec<String> = call_fcitx(proxy, "InputMethodGroups", &()).await?;
            self.multi_group = Some(groups.len() > 1);
        }
        if methods.len() > 1 || !methods.iter().all(|m| m.starts_with("keyboard-")) {
            return Ok(true);
        }
        Ok(self.multi_group.unwrap_or(false))
    }

    async fn select_next(&mut self, proxy: &Proxy<'_>, step: isize) -> Result<(), String> {
        let out = Command::new("hyprctl")
            .args(["-j", "devices"])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err("hyprctl devices failed".to_string());
        }
        let devices: HyprDevices =
            serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;

        let (group, state) = match snapshot(proxy).await {
            Ok(v) => v,
            Err(_) => {
                for cmd in layout_switches(&devices.keyboards, None, step) {
                    let _ = Command::new(&cmd[0]).args(&cmd[1..]).output();
                }
                return Ok(());
            }
        };
        self.group = Some(group);
        self.methods = Some(state.methods.clone());

        let current_candidate = if !self.pending.is_empty() {
            self.pending.as_str()
        } else if !state.current.is_empty() {
            state.current.as_str()
        } else {
            self.last.as_str()
        };
        let current = if state.methods.iter().any(|m| m == current_candidate) {
            current_candidate
        } else {
            state.methods.first().map(String::as_str).unwrap_or("")
        };

        let Some((following, index)) =
            cycle_choice(&state.methods, current, &devices.keyboards, step)
        else {
            return Ok(());
        };
        self.pending = following;
        if let Some(idx) = index {
            for cmd in layout_switches(&devices.keyboards, Some(idx), step) {
                let _ = Command::new(&cmd[0]).args(&cmd[1..]).output();
            }
        }
        let _ = self.refresh(proxy, true).await?;
        Ok(())
    }
}

fn lexically_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn profile_path(owner_env: Option<(&HashMap<String, String>, &Path)>) -> PathBuf {
    let own_env: HashMap<String, String>;
    let own_cwd: PathBuf;
    let (env_map, cwd): (&HashMap<String, String>, &Path) = match owner_env {
        Some((e, c)) => (e, c),
        None => {
            own_env = env::vars().collect();
            own_cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            (&own_env, &own_cwd)
        }
    };
    let home = env_map
        .get("HOME")
        .cloned()
        .unwrap_or_else(|| env::var("HOME").unwrap_or_else(|_| "/".to_string()));
    let dir = if let Some(fcitx_home) = env_map.get("FCITX_CONFIG_HOME").filter(|v| !v.is_empty()) {
        cwd.join(fcitx_home)
    } else {
        let xdg = env_map
            .get("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(String::as_str)
            .unwrap_or(".config");
        PathBuf::from(&home).join(xdg).join("fcitx5")
    };
    lexically_clean(&dir).join("profile")
}

async fn owner_environment(conn: &Connection) -> Option<(HashMap<String, String>, PathBuf)> {
    let dbus = fdo::DBusProxy::new(conn).await.ok()?;
    let name: zbus::names::BusName = BUS.try_into().ok()?;
    let pid = dbus.get_connection_unix_process_id(name).await.ok()?;
    let raw = fs::read(format!("/proc/{pid}/environ")).ok()?;
    let mut map = HashMap::new();
    for slice in raw.split(|&b| b == 0) {
        if let Ok(s) = std::str::from_utf8(slice) {
            if let Some((k, v)) = s.split_once('=') {
                map.insert(k.to_string(), v.to_string());
            }
        }
    }
    let cwd = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    Some((map, cwd))
}

struct InotifyWatch {
    fd: Async<OwnedFd>,
    wds: Vec<(i32, String)>,
}

impl InotifyWatch {
    fn new() -> io::Result<Self> {
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Self {
            fd: Async::new(owned)?,
            wds: Vec::new(),
        })
    }

    fn bind(&mut self, profile: &Path) {
        let raw_fd = self.fd.as_raw_fd();
        for (wd, _) in self.wds.drain(..) {
            unsafe {
                libc::inotify_rm_watch(raw_fd, wd);
            }
        }
        let mut paths = vec![profile.to_path_buf()];
        if let Ok(real) = fs::canonicalize(profile) {
            if real != profile {
                paths.push(real);
            }
        }
        let mut watched_dirs: HashSet<(PathBuf, String)> = HashSet::new();
        for p in paths {
            let (Some(parent), Some(fname)) = (p.parent(), p.file_name().and_then(|s| s.to_str()))
            else {
                continue;
            };
            if !watched_dirs.insert((parent.to_path_buf(), fname.to_string())) {
                continue;
            }
            if let Ok(cpath) = std::ffi::CString::new(parent.as_os_str().as_encoded_bytes()) {
                let mask =
                    libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE | libc::IN_ATTRIB;
                let wd = unsafe { libc::inotify_add_watch(raw_fd, cpath.as_ptr(), mask) };
                if wd >= 0 {
                    self.wds.push((wd, fname.to_string()));
                }
            }
        }
    }

    async fn wait_change(&self) -> bool {
        let mut buf = [0u8; 4096];
        loop {
            if self.fd.readable().await.is_err() {
                return false;
            }
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::Interrupted
                {
                    continue;
                }
                return false;
            }
            let n = n as usize;
            let mut offset = 0;
            let hdr_size = std::mem::size_of::<libc::inotify_event>();
            while offset + hdr_size <= n {
                let ev = unsafe { &*(buf.as_ptr().add(offset) as *const libc::inotify_event) };
                let name_len = ev.len as usize;
                let name_start = offset + hdr_size;
                let name_end = (name_start + name_len).min(n);
                let name_slice = &buf[name_start..name_end];
                let nul = name_slice
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(name_slice.len());
                if let Ok(name) = std::str::from_utf8(&name_slice[..nul]) {
                    if self
                        .wds
                        .iter()
                        .any(|(wd, target)| *wd == ev.wd && target == name)
                    {
                        return true;
                    }
                }
                offset += hdr_size + name_len;
            }
        }
    }
}

enum Event {
    Tick,
    Settle,
    ProfileChanged,
    OwnerChanged(bool),
    GroupsSignal,
    HyprEvent,
    LockChanged(bool),
    StdinLine(String),
    StdinEof,
}

fn hypr_event_relevant(line: &str, focus: &mut String) -> bool {
    // Hyprland emits activewindow and activewindowv2 on title changes too.
    // Use only the address. Two terminals can have identical titles.
    let Some((event, data)) = line.split_once(">>") else {
        return false;
    };
    match event {
        "activewindowv2" => {
            if !data.is_empty() && data == focus {
                return false;
            }
            focus.clear();
            focus.push_str(data);
            true
        }
        "openwindow" | "closewindow" | "workspace" | "activespecial" | "configreloaded" => {
            focus.clear();
            true
        }
        "activelayout" => true,
        _ => false,
    }
}

fn poll_delay(
    has_pending: bool,
    polling: bool,
    failed: bool,
    present: bool,
    locked: bool,
) -> Option<Duration> {
    if has_pending {
        Some(Duration::from_millis(50))
    } else if locked {
        None
    } else if polling {
        // An external Fcitx shortcut can change the engine in the same window
        // without a group or layout signal. Allow time for the bus round trip.
        Some(Duration::from_millis(480))
    } else if failed && present {
        Some(Duration::from_millis(2000))
    } else {
        None
    }
}

fn open_hypr_event_socket() -> Option<Async<UnixStream>> {
    let sig = env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    let runtime = env::var("XDG_RUNTIME_DIR").ok()?;
    if sig.is_empty() || runtime.is_empty() {
        return None;
    }
    let path = PathBuf::from(runtime)
        .join("hypr")
        .join(sig)
        .join(".socket2.sock");
    let stream = UnixStream::connect(path).ok()?;
    Async::new(stream).ok()
}

async fn open_lock_stream() -> Option<(Connection, MessageStream, bool)> {
    let sid = env::var("XDG_SESSION_ID").ok().filter(|s| !s.is_empty())?;
    let sys = Connection::system().await.ok()?;
    let bus = "org.freedesktop.login1";
    let mgr = Proxy::new(
        &sys,
        bus,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    .ok()?;
    let path: zbus::zvariant::OwnedObjectPath =
        mgr.call("GetSession", &(sid.as_str(),)).await.ok()?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(bus)
        .ok()?
        .path(path.as_str())
        .ok()?
        .interface("org.freedesktop.DBus.Properties")
        .ok()?
        .member("PropertiesChanged")
        .ok()?
        .build();
    fdo::DBusProxy::new(&sys)
        .await
        .ok()?
        .add_match_rule(rule)
        .await
        .ok()?;
    let stream = MessageStream::from(&sys);
    let session = Proxy::new(&sys, bus, path.as_str(), "org.freedesktop.login1.Session")
        .await
        .ok()?;
    let initial_locked = session.get_property::<bool>("LockedHint").await.ok()?;
    Some((sys, stream, initial_locked))
}

async fn run_async() -> i32 {
    let conn = match Connection::session().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };

    let proxy = match Proxy::new(&conn, BUS, PATH, INTERFACE).await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };

    if let Ok(dbus) = fdo::DBusProxy::new(&conn).await {
        if let Ok(rule) = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|b| b.interface("org.freedesktop.DBus"))
            .and_then(|b| b.member("NameOwnerChanged"))
            .and_then(|b| b.arg(0, BUS))
        {
            let _ = dbus.add_match_rule(rule.build()).await;
        }
        if let Ok(rule) = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(INTERFACE)
            .and_then(|b| b.member("InputMethodGroupsChanged"))
            .and_then(|b| b.path(PATH))
        {
            let _ = dbus.add_match_rule(rule.build()).await;
        }
    }

    let mut inotify = InotifyWatch::new().ok();
    let initial_owner = owner_environment(&conn).await;
    if let Some(w) = inotify.as_mut() {
        let p = profile_path(initial_owner.as_ref().map(|(e, c)| (e, c.as_path())));
        w.bind(&p);
    }

    let dup_stdin = unsafe { libc::dup(io::stdin().as_raw_fd()) };
    if dup_stdin < 0 {
        return 1;
    }
    let stdin_file = unsafe { fs::File::from_raw_fd(dup_stdin) };
    let Ok(async_stdin) = Async::new(stdin_file) else {
        return 1;
    };
    let mut stdin_buf = String::new();

    let mut stream = MessageStream::from(&conn);
    let hypr_sock = open_hypr_event_socket();
    let mut hypr_buf = String::new();
    let mut focus = String::new();
    let mut lock_watcher = open_lock_stream().await;
    let mut locked = lock_watcher.as_ref().map(|x| x.2).unwrap_or(false);
    let mut indicator = Indicator::new();
    let mut previous: Option<String> = None;
    let mut polling = false;
    let mut failed = false;
    let mut present = initial_owner.is_some();
    let mut next_poll: Option<Instant>;
    let mut settle_at: Option<Instant> = None;

    let do_refresh = async |indicator: &mut Indicator,
                            previous: &mut Option<String>,
                            polling: &mut bool,
                            failed: &mut bool,
                            refresh_methods: bool,
                            invalidate_groups: bool| {
        if invalidate_groups || *failed {
            indicator.invalidate();
        }
        let state = match indicator
            .refresh(&proxy, refresh_methods || invalidate_groups || *failed)
            .await
        {
            Ok(st) => {
                match indicator.switchable(&proxy, &st.methods).await {
                    Ok(p) => {
                        *polling = p;
                        *failed = false;
                    }
                    Err(_) => {
                        *failed = true;
                    }
                }
                st
            }
            Err(_) => {
                *failed = true;
                indicator.invalidate();
                indicator.pending.clear();
                indicator.last.clear();
                StateOutput::default()
            }
        };
        let line = serde_json::to_string(&state).expect("serialize state");
        if previous.as_deref() != Some(line.as_str()) {
            let stdout = io::stdout();
            let mut handle = stdout.lock();
            if writeln!(handle, "{line}").is_err() || handle.flush().is_err() {
                std::process::exit(0);
            }
            *previous = Some(line);
        }
    };

    let compute_next_poll =
        |indicator: &Indicator, polling: bool, failed: bool, present: bool, locked: bool| {
            poll_delay(
                !indicator.pending.is_empty(),
                polling,
                failed,
                present,
                locked,
            )
            .map(|d| Instant::now() + d)
        };

    do_refresh(
        &mut indicator,
        &mut previous,
        &mut polling,
        &mut failed,
        true,
        true,
    )
    .await;
    next_poll = compute_next_poll(&indicator, polling, failed, present, locked);

    loop {
        let timer_fut = async {
            match (next_poll, settle_at) {
                (Some(p), Some(s)) if s <= p => {
                    Timer::at(s).await;
                    Event::Settle
                }
                (Some(p), _) => {
                    Timer::at(p).await;
                    Event::Tick
                }
                (None, Some(s)) => {
                    Timer::at(s).await;
                    Event::Settle
                }
                (None, None) => future::pending::<Event>().await,
            }
        };

        let inotify_fut = async {
            match &inotify {
                Some(w) => {
                    if w.wait_change().await {
                        Event::ProfileChanged
                    } else {
                        future::pending::<Event>().await
                    }
                }
                None => future::pending::<Event>().await,
            }
        };

        let bus_fut = async {
            while let Some(Ok(msg)) = stream.next().await {
                let hdr = msg.header();
                if hdr.message_type() != zbus::message::Type::Signal {
                    continue;
                }
                match hdr.member().map(|m| m.as_str()) {
                    Some("NameOwnerChanged") => {
                        if let Ok((name, _old, new)) =
                            msg.body().deserialize::<(String, String, String)>()
                        {
                            if name == BUS {
                                return Event::OwnerChanged(!new.is_empty());
                            }
                        }
                    }
                    Some("InputMethodGroupsChanged") => {
                        return Event::GroupsSignal;
                    }
                    _ => {}
                }
            }
            future::pending::<Event>().await
        };

        let stdin_fut = async {
            if let Some(pos) = stdin_buf.find('\n') {
                let line = stdin_buf[..pos].to_string();
                stdin_buf.drain(..=pos);
                return Event::StdinLine(line);
            }
            let mut raw = [0u8; 4096];
            loop {
                if async_stdin.readable().await.is_err() {
                    return Event::StdinEof;
                }
                let n = unsafe {
                    libc::read(async_stdin.as_raw_fd(), raw.as_mut_ptr().cast(), raw.len())
                };
                if n == 0 {
                    return Event::StdinEof;
                }
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::Interrupted
                    {
                        continue;
                    }
                    return Event::StdinEof;
                }
                stdin_buf.push_str(&String::from_utf8_lossy(&raw[..n as usize]));
                if let Some(pos) = stdin_buf.find('\n') {
                    let line = stdin_buf[..pos].to_string();
                    stdin_buf.drain(..=pos);
                    return Event::StdinLine(line);
                }
            }
        };

        let hypr_fut = async {
            let Some(sock) = hypr_sock.as_ref() else {
                return future::pending::<Event>().await;
            };
            let mut raw = [0u8; 4096];
            loop {
                while let Some(pos) = hypr_buf.find('\n') {
                    let line = hypr_buf[..pos].to_string();
                    hypr_buf.drain(..=pos);
                    if hypr_event_relevant(&line, &mut focus) && !locked {
                        return Event::HyprEvent;
                    }
                }
                if sock.readable().await.is_err() {
                    return future::pending::<Event>().await;
                }
                let n = unsafe { libc::read(sock.as_raw_fd(), raw.as_mut_ptr().cast(), raw.len()) };
                if n == 0 {
                    return future::pending::<Event>().await;
                }
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::Interrupted
                    {
                        continue;
                    }
                    return future::pending::<Event>().await;
                }
                hypr_buf.push_str(&String::from_utf8_lossy(&raw[..n as usize]));
            }
        };

        let lock_fut = async {
            let Some((_sys, ref mut lstream, _)) = lock_watcher.as_mut() else {
                return future::pending::<Event>().await;
            };
            while let Some(Ok(msg)) = lstream.next().await {
                if let Ok((iface, changed, _invalidated)) = msg.body().deserialize::<(
                    String,
                    HashMap<String, zbus::zvariant::OwnedValue>,
                    Vec<String>,
                )>() {
                    if iface == "org.freedesktop.login1.Session" {
                        if let Some(val) = changed.get("LockedHint") {
                            if let Ok(b) = bool::try_from(val) {
                                return Event::LockChanged(b);
                            }
                        }
                    }
                }
            }
            future::pending::<Event>().await
        };

        let ev = future::race(
            future::race(
                future::race(timer_fut, inotify_fut),
                future::race(bus_fut, stdin_fut),
            ),
            future::race(hypr_fut, lock_fut),
        )
        .await;

        match ev {
            Event::StdinEof => break,
            Event::Tick | Event::HyprEvent => {
                do_refresh(
                    &mut indicator,
                    &mut previous,
                    &mut polling,
                    &mut failed,
                    false,
                    false,
                )
                .await;
                next_poll = compute_next_poll(&indicator, polling, failed, present, locked);
            }
            Event::LockChanged(is_locked) => {
                locked = is_locked;
                if !locked {
                    do_refresh(
                        &mut indicator,
                        &mut previous,
                        &mut polling,
                        &mut failed,
                        false,
                        false,
                    )
                    .await;
                }
                next_poll = compute_next_poll(&indicator, polling, failed, present, locked);
            }
            Event::Settle => {
                settle_at = None;
                do_refresh(
                    &mut indicator,
                    &mut previous,
                    &mut polling,
                    &mut failed,
                    true,
                    true,
                )
                .await;
                next_poll = compute_next_poll(&indicator, polling, failed, present, locked);
            }
            Event::ProfileChanged | Event::GroupsSignal => {
                settle_at = Some(Instant::now() + Duration::from_millis(200));
            }
            Event::OwnerChanged(running) => {
                present = running;
                if running {
                    if let Some(w) = inotify.as_mut() {
                        let env_info = owner_environment(&conn).await;
                        let p = profile_path(env_info.as_ref().map(|(e, c)| (e, c.as_path())));
                        w.bind(&p);
                    }
                }
                settle_at = Some(Instant::now() + Duration::from_millis(200));
            }
            Event::StdinLine(line) => {
                if line == "cycle" || line == "cycle back" {
                    let step = if line == "cycle back" { -1 } else { 1 };
                    if indicator.select_next(&proxy, step).await.is_err() {
                        indicator.pending.clear();
                    }
                    do_refresh(
                        &mut indicator,
                        &mut previous,
                        &mut polling,
                        &mut failed,
                        true,
                        false,
                    )
                    .await;
                    next_poll = compute_next_poll(&indicator, polling, failed, present, locked);
                }
            }
        }
    }

    0
}

pub fn run() -> i32 {
    future::block_on(run_async())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_layouts_and_engines_in_order() {
        let keyboards = vec![HyprKeyboard {
            name: "physical".to_string(),
            layout: "us,dk".to_string(),
            active_layout_index: 0,
        }];
        let methods = vec![
            "keyboard-us".to_string(),
            "mozc".to_string(),
            "hangul".to_string(),
        ];
        assert_eq!(
            cycle_choice(&methods, "keyboard-us", &keyboards, 1),
            Some(("keyboard-us".to_string(), Some(1)))
        );
        assert_eq!(
            cycle_choice(&methods, "keyboard-us", &keyboards, -1),
            Some(("hangul".to_string(), None))
        );
        assert_eq!(
            cycle_choice(&methods, "mozc", &keyboards, -1),
            Some(("keyboard-us".to_string(), Some(1)))
        );
    }

    #[test]
    fn profile_path_respects_fcitx_and_xdg_env() {
        let mut env = HashMap::new();
        env.insert("HOME".to_string(), "/home/test".to_string());
        env.insert("XDG_CONFIG_HOME".to_string(), "/xdg".to_string());
        env.insert("FCITX_CONFIG_HOME".to_string(), "/fcitx".to_string());
        assert_eq!(
            profile_path(Some((&env, Path::new("/")))),
            PathBuf::from("/fcitx/profile")
        );
        env.remove("FCITX_CONFIG_HOME");
        assert_eq!(
            profile_path(Some((&env, Path::new("/")))),
            PathBuf::from("/xdg/fcitx5/profile")
        );
    }

    #[test]
    fn poll_delay_pauses_when_locked_and_relaxes_when_idle() {
        assert_eq!(
            poll_delay(true, true, false, true, true),
            Some(Duration::from_millis(50))
        );
        assert_eq!(poll_delay(false, true, false, true, true), None);
        assert_eq!(
            poll_delay(false, true, false, true, false),
            Some(Duration::from_millis(480))
        );
        assert_eq!(
            poll_delay(false, false, true, true, false),
            Some(Duration::from_millis(2000))
        );
        assert_eq!(poll_delay(false, false, false, true, false), None);
    }

    #[test]
    fn hypr_event_filter_matches_layout_and_focus_events() {
        let mut focus = String::new();
        let mut check = |line| hypr_event_relevant(line, &mut focus);
        assert!(check("activelayout>>at-translated,German"));
        assert!(check("activewindowv2>>dead1"));
        for _ in 0..600 {
            assert!(!check("windowtitlev2>>dead1,working"));
            assert!(!check("activewindow>>foot,bash"));
            assert!(!check("activewindowv2>>dead1"));
        }
        assert!(check("activewindowv2>>dead2"));
        assert!(check("closewindow>>dead2"));
        assert!(check("activewindowv2>>dead2"));
        assert!(check("activewindowv2>>"));
        assert!(check("activewindowv2>>"));
        assert!(!check("mousev2>>100,200"));
    }
}
