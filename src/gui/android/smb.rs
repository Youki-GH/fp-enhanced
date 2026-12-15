use super::{
    ACCENT, DANGER, FpApp, Insets, Mode, MUTED, Tab, dirs, is_video, primary_button,
    storage_too_low,
};
use crate::commands::job::{DirectTarget, JobSource, RemoteJobInput};
use crate::ffmpeg::runner::DirectWriter;
use crate::gui::{QueueItem, Status, WARNING};
use crate::planner::compression::{self, SizeTarget};
use crate::ui::prompts::human_size;
use eframe::egui;
use serde::{Deserialize, Serialize};
use smb2::{ClientConfig, DirectoryEntry, FileWriter, SmbClient, Tree};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CANCELLED: &str = "download cancelled";
const SMB_TIMEOUT: Duration = Duration::from_secs(8);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const DIRECT_WRITE_CHUNK: usize = 1024 * 1024;
static BRIDGE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct SmbAuth {
    addr: String,
    username: String,
    password: String,
    domain: String,
}

struct RemoteFile {
    path: String,
}

#[derive(Clone)]
struct RemoteShare {
    name: String,
    comment: String,
}

#[derive(Clone)]
struct RemoteEntry {
    name: String,
    is_dir: bool,
    size: u64,
}

struct WorkerSession {
    config: SmbAuth,
    client: SmbClient,
    share: Option<String>,
    tree: Option<Tree>,
}

#[derive(Clone)]
struct SmbOutputTarget {
    auth: SmbAuth,
    share: String,
    folder: String,
    display: String,
}

impl SmbOutputTarget {
    fn remote_path(&self, name: &str) -> String {
        join_remote(&self.folder, name)
    }

    fn file_display(&self, name: &str) -> String {
        if self.display.ends_with('/') {
            format!("{}{}", self.display, name)
        } else {
            format!("{}/{}", self.display, name)
        }
    }
}

/// A remote SMB video queued for direct processing. The credentials stay in
/// memory only, like the selected SMB output folder.
#[derive(Clone)]
pub(crate) struct SmbInputSource {
    auth: SmbAuth,
    server_label: String,
    share: String,
    folder: String,
    remote_path: String,
    size: u64,
    display: String,
}

impl SmbInputSource {
    pub(crate) fn display_path(&self) -> PathBuf {
        PathBuf::from(&self.display)
    }

    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    pub(crate) fn into_job_input(self) -> Box<dyn RemoteJobInput> {
        Box::new(SmbRemoteJobInput::new(self))
    }

    fn same_folder_target(&self) -> SmbOutputTarget {
        SmbOutputTarget {
            auth: self.auth.clone(),
            share: self.share.clone(),
            folder: self.folder.clone(),
            display: remote_display(&self.server_label, &self.share, &self.folder),
        }
    }
}

struct SmbRemoteJobInput {
    source: SmbInputSource,
    bridge: Option<SmbBridge>,
}

struct SmbBridge {
    url: String,
    size: u64,
    shutdown: Option<Arc<AtomicBool>>,
    thread: Option<thread::JoinHandle<()>>,
}

struct SmbDirectTarget {
    target: SmbOutputTarget,
    file_name: String,
    muxer: &'static str,
    job_id: u64,
}

struct SmbDirectWriter {
    runtime: tokio::runtime::Runtime,
    client: Option<SmbClient>,
    tree: Option<Tree>,
    writer: Option<FileWriter>,
    buffer: Vec<u8>,
    temp_remote: String,
    final_remote: String,
    file_name: String,
    display: String,
    bytes: u64,
}

pub(crate) struct SmbPlannedOutput {
    pub(crate) remote_display: String,
    pub(crate) direct: bool,
    pub(crate) output: PathBuf,
    pub(crate) staging_upload: Option<(PathBuf, String)>,
    pub(crate) direct_target: Option<Box<dyn DirectTarget>>,
}

struct UploadRequest {
    target: SmbOutputTarget,
    file_name: String,
    cancel: Arc<AtomicBool>,
}

enum UploadCommand {
    Upload {
        job_id: u64,
        target: SmbOutputTarget,
        local: PathBuf,
        remote_name: String,
        cancel: Arc<AtomicBool>,
    },
}

enum UploadEvent {
    Progress {
        job_id: u64,
        done: u64,
        total: u64,
    },
    Finished {
        job_id: u64,
        result: Result<(), String>,
    },
}

struct UploadSession {
    auth: SmbAuth,
    client: SmbClient,
    tree: Tree,
    share: String,
}

enum SmbCommand {
    Connect {
        id: u64,
        config: SmbAuth,
        share: Option<String>,
    },
    ListShares {
        id: u64,
    },
    OpenShare {
        id: u64,
        share: String,
        path: String,
    },
    ListDir {
        id: u64,
        path: String,
    },
    Download {
        id: u64,
        dest_root: PathBuf,
        files: Vec<RemoteFile>,
        cancel: Arc<AtomicBool>,
    },
    Disconnect,
}

enum ConnectOutcome {
    Shares(Vec<RemoteShare>),
    ShareListError(String),
    Entries {
        share: String,
        path: String,
        entries: Vec<RemoteEntry>,
    },
}

enum SmbEvent {
    Connected {
        id: u64,
        result: Result<ConnectOutcome, String>,
    },
    Shares {
        id: u64,
        result: Result<Vec<RemoteShare>, String>,
    },
    Directory {
        id: u64,
        share: String,
        path: String,
        result: Result<Vec<RemoteEntry>, String>,
    },
    DownloadProgress {
        id: u64,
        index: usize,
        count: usize,
        name: String,
        done: u64,
        total: u64,
    },
    Downloaded {
        id: u64,
        result: Result<Vec<PathBuf>, String>,
    },
}

#[derive(Clone, Default)]
struct SmbForm {
    server: String,
    share: String,
    username: String,
    password: String,
    domain: String,
}

impl SmbForm {
    fn without_password(&self) -> Self {
        Self {
            server: self.server.clone(),
            share: self.share.clone(),
            username: self.username.clone(),
            password: String::new(),
            domain: self.domain.clone(),
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SavedSmbProfile {
    server: String,
    share: String,
    username: String,
    domain: String,
}

fn smb_profile_path() -> Option<PathBuf> {
    dirs()
        .internal
        .as_ref()
        .or(dirs().external.as_ref())
        .map(|base| base.join("smb-profile.json"))
}

fn load_smb_profile() -> SmbForm {
    let Some(path) = smb_profile_path() else {
        return SmbForm::default();
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return SmbForm::default();
    };
    let Ok(profile) = serde_json::from_str::<SavedSmbProfile>(&text) else {
        return SmbForm::default();
    };
    SmbForm {
        server: profile.server,
        share: profile.share,
        username: profile.username,
        password: String::new(),
        domain: profile.domain,
    }
}

fn save_smb_profile(form: &SmbForm) {
    let Some(path) = smb_profile_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let profile = SavedSmbProfile {
        server: form.server.clone(),
        share: form.share.clone(),
        username: form.username.clone(),
        domain: form.domain.clone(),
    };
    if let Ok(text) = serde_json::to_string_pretty(&profile) {
        let _ = fs::write(path, text);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Connect,
    Shares,
    Browser,
}

enum PendingAction {
    Connect { share: Option<String> },
    ListShares,
    OpenShare,
    ListDir,
}

impl PendingAction {
    fn busy_label(&self) -> &'static str {
        match self {
            Self::Connect { share: None } => "Connecting...",
            Self::Connect { share: Some(_) } | Self::OpenShare => "Opening share...",
            Self::ListShares => "Listing shares...",
            Self::ListDir => "Loading folder...",
        }
    }
}

enum ReadyInputs {
    Local(Vec<PathBuf>),
    Remote(Vec<SmbInputSource>),
}

struct DownloadView {
    id: u64,
    index: usize,
    count: usize,
    name: String,
    done: u64,
    total: u64,
    cancelling: bool,
}

pub(super) struct SmbState {
    tx: Sender<SmbCommand>,
    rx: Receiver<SmbEvent>,
    upload_tx: Sender<UploadCommand>,
    upload_rx: Receiver<UploadEvent>,
    uploads: HashMap<u64, UploadRequest>,
    next_id: u64,
    open: bool,
    mode: Mode,
    screen: Screen,
    form: SmbForm,
    last: SmbForm,
    auth: Option<SmbAuth>,
    output: Option<SmbOutputTarget>,
    pending: Option<(u64, PendingAction)>,
    error: String,
    server_label: String,
    shares: Vec<RemoteShare>,
    manual_share: String,
    share_list_failed: bool,
    share: String,
    path: String,
    entries: Vec<RemoteEntry>,
    selected: Vec<String>,
    download: Option<DownloadView>,
    cancel_download: Option<Arc<AtomicBool>>,
    ready_inputs: Option<ReadyInputs>,
}

impl SmbState {
    pub(super) fn new() -> Self {
        let (tx, rx) = spawn_worker();
        let (upload_tx, upload_rx) = spawn_upload_worker();
        let last = load_smb_profile();
        Self {
            tx,
            rx,
            upload_tx,
            upload_rx,
            uploads: HashMap::new(),
            next_id: 1,
            open: false,
            mode: Mode::Inputs,
            screen: Screen::Connect,
            form: last.clone(),
            last,
            auth: None,
            output: None,
            pending: None,
            error: String::new(),
            server_label: String::new(),
            shares: Vec::new(),
            manual_share: String::new(),
            share_list_failed: false,
            share: String::new(),
            path: String::new(),
            entries: Vec::new(),
            selected: Vec::new(),
            download: None,
            cancel_download: None,
            ready_inputs: None,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn open(&mut self, mode: Mode) {
        self.open = true;
        self.mode = mode;
        self.screen = Screen::Connect;
        self.form = self.last.clone();
        self.form.password.clear();
        self.pending = None;
        self.error.clear();
        self.server_label.clear();
        self.shares.clear();
        self.manual_share.clear();
        self.share_list_failed = false;
        self.share.clear();
        self.path.clear();
        self.entries.clear();
        self.selected.clear();
        self.download = None;
        self.cancel_download = None;
        self.ready_inputs = None;
    }

    pub(super) fn close(&mut self) {
        if let Some(cancel) = self.cancel_download.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if self.open {
            self.last = self.form.without_password();
            save_smb_profile(&self.last);
        }
        self.open = false;
        self.auth = None;
        self.screen = Screen::Connect;
        self.pending = None;
        self.error.clear();
        self.shares.clear();
        self.share_list_failed = false;
        self.share.clear();
        self.path.clear();
        self.entries.clear();
        self.selected.clear();
        self.download = None;
        self.ready_inputs = None;
        let _ = self.tx.send(SmbCommand::Disconnect);
    }

    fn take_ready_inputs(&mut self) -> Option<ReadyInputs> {
        self.ready_inputs.take()
    }

    fn selected_bytes(&self) -> u64 {
        self.entries
            .iter()
            .filter(|entry| !entry.is_dir)
            .filter(|entry| {
                let path = join_remote(&self.path, &entry.name);
                self.selected.contains(&path)
            })
            .fold(0u64, |sum, entry| sum.saturating_add(entry.size))
    }

    fn selected_sources(&self) -> Vec<SmbInputSource> {
        let Some(auth) = self.auth.clone() else {
            return Vec::new();
        };
        if self.share.is_empty() || self.server_label.is_empty() {
            return Vec::new();
        }
        let mut sources = Vec::new();
        for entry in &self.entries {
            if entry.is_dir {
                continue;
            }
            let remote_path = join_remote(&self.path, &entry.name);
            if !self.selected.contains(&remote_path) {
                continue;
            }
            let display = remote_display(&self.server_label, &self.share, &remote_path);
            sources.push(SmbInputSource {
                auth: auth.clone(),
                server_label: self.server_label.clone(),
                share: self.share.clone(),
                folder: parent_remote(&remote_path).unwrap_or_default(),
                remote_path,
                size: entry.size,
                display,
            });
        }
        sources
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn send(&mut self, command: SmbCommand) -> bool {
        if self.tx.send(command).is_err() {
            self.error = "The SMB client stopped unexpectedly.".into();
            false
        } else {
            true
        }
    }

    fn start_connect(&mut self, config: SmbAuth, share: Option<String>) {
        self.error.clear();
        self.auth = Some(config.clone());
        self.last = self.form.without_password();
        save_smb_profile(&self.last);
        self.manual_share = share.clone().unwrap_or_default();
        let id = self.next_id();
        self.pending = Some((id, PendingAction::Connect { share: share.clone() }));
        if !self.send(SmbCommand::Connect { id, config, share }) {
            self.pending = None;
        }
    }

    fn start_list_shares(&mut self) {
        self.error.clear();
        let id = self.next_id();
        self.pending = Some((id, PendingAction::ListShares));
        if !self.send(SmbCommand::ListShares { id }) {
            self.pending = None;
        }
    }

    fn start_open_share(&mut self, share: String) {
        self.error.clear();
        self.last = self.form.without_password();
        save_smb_profile(&self.last);
        let id = self.next_id();
        self.pending = Some((id, PendingAction::OpenShare));
        if !self.send(SmbCommand::OpenShare {
            id,
            share,
            path: String::new(),
        }) {
            self.pending = None;
        }
    }

    fn start_list_dir(&mut self, path: String) {
        self.error.clear();
        let id = self.next_id();
        self.pending = Some((id, PendingAction::ListDir));
        if !self.send(SmbCommand::ListDir { id, path }) {
            self.pending = None;
        }
    }

    fn start_download(&mut self, dest_root: PathBuf, files: Vec<RemoteFile>) {
        if files.is_empty() {
            return;
        }
        self.error.clear();
        let id = self.next_id();
        let cancel = Arc::new(AtomicBool::new(false));
        let name = file_name(&files[0].path);
        let count = files.len();
        self.download = Some(DownloadView {
            id,
            index: 0,
            count,
            name,
            done: 0,
            total: 0,
            cancelling: false,
        });
        self.cancel_download = Some(cancel.clone());
        if !self.send(SmbCommand::Download {
            id,
            dest_root,
            files,
            cancel,
        }) {
            self.download = None;
            self.cancel_download = None;
        }
    }

    fn cancel_download(&mut self) {
        if let Some(cancel) = &self.cancel_download {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(download) = self.download.as_mut() {
            download.cancelling = true;
        }
    }

    fn pending_label(&self) -> Option<&'static str> {
        self.pending.as_ref().map(|(_, action)| action.busy_label())
    }

    fn back_to_connect(&mut self) {
        self.screen = Screen::Connect;
        self.pending = None;
        self.shares.clear();
        self.share_list_failed = false;
        self.error.clear();
        let manual = self.manual_share.trim().to_string();
        if !manual.is_empty() {
            self.form.share = manual;
        }
    }

    pub(super) fn clear_output(&mut self) {
        self.output = None;
    }

    fn output_target(&self) -> Option<SmbOutputTarget> {
        let auth = self.auth.clone()?;
        if self.share.is_empty() || self.server_label.is_empty() {
            return None;
        }
        let display = remote_display(&self.server_label, &self.share, &self.path);
        Some(SmbOutputTarget {
            auth,
            share: self.share.clone(),
            folder: self.path.clone(),
            display,
        })
    }

    fn open_shares_screen(&mut self) {
        self.screen = Screen::Shares;
        self.shares.clear();
        self.share_list_failed = false;
        self.manual_share = self.share.clone();
        self.start_list_shares();
    }

    fn poll_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                SmbEvent::Connected { id, result } => {
                    let matches = matches!(
                        &self.pending,
                        Some((pending_id, PendingAction::Connect { .. })) if *pending_id == id
                    );
                    if !matches {
                        continue;
                    }
                    let Some((_, PendingAction::Connect { share })) = self.pending.take() else {
                        continue;
                    };
                    match result {
                        Ok(ConnectOutcome::Shares(shares)) => {
                            self.shares = shares;
                            self.share_list_failed = false;
                            self.error.clear();
                            self.manual_share.clear();
                            self.screen = Screen::Shares;
                        }
                        Ok(ConnectOutcome::ShareListError(error)) => {
                            self.shares.clear();
                            self.share_list_failed = true;
                            self.error = error;
                            self.screen = Screen::Shares;
                            if self.manual_share.is_empty() {
                                self.manual_share = share.unwrap_or_default();
                            }
                        }
                        Ok(ConnectOutcome::Entries {
                            share,
                            path,
                            entries,
                        }) => {
                            self.error.clear();
                            self.share = share;
                            self.path = path;
                            self.entries = entries;
                            self.selected.clear();
                            self.screen = Screen::Browser;
                        }
                        Err(error) => {
                            self.error = error;
                            self.screen = Screen::Connect;
                        }
                    }
                }
                SmbEvent::Shares { id, result } => {
                    let matches = matches!(
                        &self.pending,
                        Some((pending_id, PendingAction::ListShares)) if *pending_id == id
                    );
                    if !matches {
                        continue;
                    }
                    self.pending = None;
                    match result {
                        Ok(shares) => {
                            self.shares = shares;
                            self.share_list_failed = false;
                            self.error.clear();
                            self.screen = Screen::Shares;
                        }
                        Err(error) => {
                            self.shares.clear();
                            self.share_list_failed = true;
                            self.error = error;
                            self.screen = Screen::Shares;
                        }
                    }
                }
                SmbEvent::Directory {
                    id,
                    share,
                    path,
                    result,
                } => {
                    let matches = matches!(
                        &self.pending,
                        Some((pending_id, action))
                            if *pending_id == id
                                && matches!(
                                    action,
                                    PendingAction::OpenShare | PendingAction::ListDir
                                )
                    );
                    if !matches {
                        continue;
                    }
                    self.pending = None;
                    match result {
                        Ok(entries) => {
                            self.error.clear();
                            self.share = share;
                            self.path = path;
                            self.entries = entries;
                            self.selected.clear();
                            self.screen = Screen::Browser;
                        }
                        Err(error) => {
                            self.error = error;
                        }
                    }
                }
                SmbEvent::DownloadProgress {
                    id,
                    index,
                    count,
                    name,
                    done,
                    total,
                } => {
                    if let Some(download) = self.download.as_mut() {
                        if download.id == id {
                            download.index = index;
                            download.count = count;
                            download.name = name;
                            download.done = done;
                            download.total = total;
                        }
                    }
                }
                SmbEvent::Downloaded { id, result } => {
                    let current = self
                        .download
                        .as_ref()
                        .is_some_and(|download| download.id == id);
                    if !current {
                        continue;
                    }
                    self.download = None;
                    self.cancel_download = None;
                    match result {
                        Ok(paths) => {
                            self.selected.clear();
                            self.ready_inputs = Some(ReadyInputs::Local(paths));
                        }
                        Err(error) => {
                            if error != CANCELLED {
                                self.error = error;
                            }
                        }
                    }
                }
            }
        }
    }
}

enum UiAction {
    Back,
    Connect,
    OpenShare(String),
    ToggleFile(String),
    ClearSelection,
    Download,
    DirectAdd,
    CancelDownload,
    Up,
    Shares,
    Refresh,
    OpenFolder(String),
    UseOutputFolder,
}

impl FpApp {
    pub(super) fn android_smb_screen(&mut self, ctx: &egui::Context) {
        let insets = self.android.insets();
        let direct_smb = self.direct_smb;
        let busy = self.android.smb.pending.is_some() || self.android.smb.download.is_some();
        if busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        let mut action: Option<UiAction> = None;
        {
            let smb = &mut self.android.smb;
            match smb.screen {
                Screen::Connect => {
                    let busy = smb.pending.is_some();
                    let back_label = if busy { "Cancel" } else { "Back" };
                    if smb_top_bar(ctx, insets, "Connect to SMB", back_label) {
                        action = Some(UiAction::Back);
                    }
                    egui::TopBottomPanel::bottom("android_smb_bottom").show(ctx, |ui| {
                        ui.add_space(8.0);
                        if busy {
                            if let Some(label) = smb.pending_label() {
                                smb_busy_row(ui, label);
                            }
                            ui.add_space(6.0);
                        }
                        let label = if busy {
                            smb.pending_label().unwrap_or("Connecting...")
                        } else {
                            "Connect"
                        };
                        if primary_button(ui, !busy, label, 52.0).clicked() {
                            action = Some(UiAction::Connect);
                        }
                        ui.add_space(8.0 + insets.bottom);
                    });
                    egui::CentralPanel::default().show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("android_smb_connect_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.add_space(8.0);
                                let intro = match smb.mode {
                                    Mode::Inputs => {
                                        "Browse videos from a computer or NAS sharing files over SMB."
                                    }
                                    Mode::OutputDir => {
                                        "Choose an SMB folder for compressed videos."
                                    }
                                };
                                ui.label(egui::RichText::new(intro).small().color(MUTED));
                                ui.add_space(12.0);
                                form_field(
                                    ui,
                                    "Server (host, IP, or smb://...)",
                                    &mut smb.form.server,
                                    false,
                                    !busy,
                                );
                                form_field(
                                    ui,
                                    "Share (optional, blank to list shares)",
                                    &mut smb.form.share,
                                    false,
                                    !busy,
                                );
                                form_field(
                                    ui,
                                    "Username (optional, blank for guest)",
                                    &mut smb.form.username,
                                    false,
                                    !busy,
                                );
                                form_field(
                                    ui,
                                    "Password",
                                    &mut smb.form.password,
                                    true,
                                    !busy,
                                );
                                form_field(
                                    ui,
                                    "Domain (optional, usually blank)",
                                    &mut smb.form.domain,
                                    false,
                                    !busy,
                                );
                                if !smb.error.is_empty() {
                                    smb_error_banner(ui, &smb.error);
                                    ui.add_space(8.0);
                                }
                                let note = match (smb.mode, direct_smb) {
                                    (Mode::Inputs, true) => {
                                        "Direct SMB is on: selected videos are processed without downloading."
                                    }
                                    (Mode::Inputs, false) => {
                                        "Selected videos are downloaded to app storage before compression, or processed directly when storage is low."
                                    }
                                    (Mode::OutputDir, true) => {
                                        "Direct SMB is on: compressed videos are written directly to this folder."
                                    }
                                    (Mode::OutputDir, false) => {
                                        "Videos are compressed locally, then uploaded to the chosen SMB folder (or written directly when storage is low)."
                                    }
                                };
                                ui.label(egui::RichText::new(note).small().color(MUTED));
                                ui.add_space(12.0);
                            });
                    });
                }
                Screen::Shares => {
                    let busy = smb.pending.is_some();
                    let manual_mode = smb.shares.is_empty() || smb.share_list_failed;
                    let show_manual = !busy && manual_mode;
                    if smb_top_bar(ctx, insets, "Choose share", "Back") {
                        action = Some(UiAction::Back);
                    }
                    egui::TopBottomPanel::bottom("android_smb_bottom").show(ctx, |ui| {
                        ui.add_space(8.0);
                        if busy {
                            if let Some(label) = smb.pending_label() {
                                smb_busy_row(ui, label);
                            }
                        } else if show_manual {
                            let enabled = !smb.manual_share.trim().is_empty();
                            if primary_button(ui, enabled, "Open share", 52.0).clicked() {
                                action =
                                    Some(UiAction::OpenShare(smb.manual_share.trim().to_string()));
                            }
                        } else if !manual_mode {
                            let hint = match smb.mode {
                                Mode::Inputs => "Tap a share to browse its videos.",
                                Mode::OutputDir => "Tap a share to choose an output folder.",
                            };
                            ui.label(egui::RichText::new(hint).small().color(MUTED));
                        }
                        ui.add_space(8.0 + insets.bottom);
                    });
                    egui::CentralPanel::default().show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("android_smb_shares_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new(format!("Server: {}", smb.server_label))
                                        .small()
                                        .color(MUTED),
                                );
                                ui.add_space(6.0);
                                if busy {
                                    smb_busy_row(ui, smb.pending_label().unwrap_or("Loading..."));
                                    ui.add_space(8.0);
                                }
                                if !smb.error.is_empty() {
                                    smb_error_banner(ui, &smb.error);
                                    ui.add_space(8.0);
                                }
                                if !smb.shares.is_empty() {
                                    ui.scope(|ui| {
                                        ui.spacing_mut().item_spacing.y = 6.0;
                                        for share in &smb.shares {
                                            let row_size =
                                                egui::vec2(ui.available_width(), 56.0);
                                            let label = if share.comment.trim().is_empty() {
                                                share.name.clone()
                                            } else {
                                                format!("{}  ·  {}", share.name, share.comment.trim())
                                            };
                                            let row = ui
                                                .allocate_ui_with_layout(
                                                    row_size,
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    )
                                                    .with_main_align(egui::Align::Min),
                                                    |ui| {
                                                        ui.add_enabled(
                                                            !busy,
                                                            egui::Button::new(label)
                                                                .corner_radius(6.0)
                                                                .truncate()
                                                                .min_size(row_size),
                                                        )
                                                    },
                                                )
                                                .inner;
                                            if row.clicked() {
                                                action = Some(UiAction::OpenShare(
                                                    share.name.clone(),
                                                ));
                                            }
                                        }
                                    });
                                } else if !busy {
                                    ui.label(egui::RichText::new("No shares listed.").color(MUTED));
                                    ui.add_space(6.0);
                                }
                                if show_manual {
                                    ui.add_space(14.0);
                                    ui.label(egui::RichText::new("Share name").small().color(MUTED));
                                    let edit = egui::TextEdit::singleline(&mut smb.manual_share)
                                        .hint_text("e.g. Videos")
                                        .desired_width(f32::INFINITY)
                                        .min_size(egui::vec2(0.0, 48.0));
                                    ui.add_enabled(!busy, edit);
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(
                                            "Enter a share name directly if it isn't listed above.",
                                        )
                                        .small()
                                        .color(MUTED),
                                    );
                                }
                                ui.add_space(12.0);
                            });
                    });
                }
                Screen::Browser => {
                    let output_mode = smb.mode == Mode::OutputDir;
                    let downloading = smb.download.is_some() && !output_mode;
                    let busy = smb.pending.is_some();
                    let left_label = if downloading { "Cancel" } else { "Back" };
                    let title = if output_mode {
                        "Choose output folder"
                    } else {
                        "Add videos"
                    };
                    if smb_top_bar(ctx, insets, title, left_label) {
                        action = Some(UiAction::Back);
                    }
                    egui::TopBottomPanel::bottom("android_smb_bottom").show(ctx, |ui| {
                        ui.add_space(8.0);
                        if output_mode {
                            ui.label(
                                egui::RichText::new(
                                    "Compressed videos are uploaded to this folder.",
                                )
                                .small()
                                .color(MUTED),
                            );
                            ui.add_space(4.0);
                            if primary_button(ui, !busy, "Use this folder", 52.0).clicked() {
                                action = Some(UiAction::UseOutputFolder);
                            }
                        } else if let Some(download) = &smb.download {
                            let fraction = if download.total > 0 {
                                (download.done as f32 / download.total as f32).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Downloading {} of {}",
                                        download.index + 1,
                                        download.count
                                    ))
                                    .strong(),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{:.0}%",
                                                fraction * 100.0
                                            ))
                                            .small()
                                            .color(MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&download.name).small().color(MUTED),
                                )
                                .truncate(),
                            );
                            ui.add(
                                egui::ProgressBar::new(fraction)
                                    .desired_height(14.0)
                                    .fill(ACCENT),
                            );
                            if download.total > 0 {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} of {}",
                                        human_size(download.done),
                                        human_size(download.total)
                                    ))
                                    .small()
                                    .color(MUTED),
                                );
                            }
                            let label = if download.cancelling {
                                "Cancelling..."
                            } else {
                                "Cancel download"
                            };
                            if ui
                                .add_enabled(
                                    !download.cancelling,
                                    egui::Button::new(label)
                                        .min_size(egui::vec2(ui.available_width(), 48.0)),
                                )
                                .clicked()
                            {
                                action = Some(UiAction::CancelDownload);
                            }
                        } else {
                            let selected = smb.selected.len();
                            let selected_bytes = smb.selected_bytes();
                            let low_storage = selected > 0 && storage_too_low(selected_bytes);
                            let direct_add = selected > 0 && (direct_smb || low_storage);
                            ui.horizontal(|ui| {
                                let text = match selected {
                                    0 => "No videos selected".to_string(),
                                    1 => "1 video selected".to_string(),
                                    n => format!("{n} videos selected"),
                                };
                                let color = if selected > 0 { ACCENT } else { MUTED };
                                ui.label(egui::RichText::new(text).color(color));
                                if selected > 0 {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new("Clear")
                                                        .min_size(egui::vec2(0.0, 44.0)),
                                                )
                                                .clicked()
                                            {
                                                action = Some(UiAction::ClearSelection);
                                            }
                                        },
                                    );
                                }
                            });
                            if direct_add {
                                let (text, color) = if low_storage {
                                    (
                                        "Storage is low — processing directly from SMB without downloading.",
                                        WARNING,
                                    )
                                } else {
                                    (
                                        "Direct SMB is on — processing from SMB without downloading.",
                                        ACCENT,
                                    )
                                };
                                ui.label(egui::RichText::new(text).small().color(color));
                            } else {
                                ui.label(
                                    egui::RichText::new(
                                        "Remote videos are copied to app storage before compression (direct SMB when storage is low).",
                                    )
                                    .small()
                                    .color(MUTED),
                                );
                            }
                            ui.add_space(4.0);
                            let label = if direct_add {
                                match selected {
                                    1 => "Process directly (1 video)".to_string(),
                                    n => format!("Process directly ({n} videos)"),
                                }
                            } else {
                                match selected {
                                    0 => "Select videos above".to_string(),
                                    1 => "Download & add 1 video".to_string(),
                                    n => format!("Download & add {n} videos"),
                                }
                            };
                            let enabled = selected > 0 && !busy;
                            if primary_button(ui, enabled, &label, 52.0).clicked() {
                                action = Some(if direct_add {
                                    UiAction::DirectAdd
                                } else {
                                    UiAction::Download
                                });
                            }
                        }
                        ui.add_space(8.0 + insets.bottom);
                    });
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.add_space(8.0);
                        if !smb.error.is_empty() {
                            smb_error_banner(ui, &smb.error);
                            ui.add_space(8.0);
                        }
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(
                                    !busy && !smb.path.is_empty(),
                                    egui::Button::new("Up")
                                        .min_size(egui::vec2(0.0, 44.0)),
                                )
                                .clicked()
                            {
                                action = Some(UiAction::Up);
                            }
                            if ui
                                .add_enabled(
                                    !busy,
                                    egui::Button::new("Shares")
                                        .min_size(egui::vec2(0.0, 44.0)),
                                )
                                .clicked()
                            {
                                action = Some(UiAction::Shares);
                            }
                            if ui
                                .add_enabled(
                                    !busy,
                                    egui::Button::new("Refresh")
                                        .min_size(egui::vec2(0.0, 44.0)),
                                )
                                .clicked()
                            {
                                action = Some(UiAction::Refresh);
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(remote_display(
                                        &smb.server_label,
                                        &smb.share,
                                        &smb.path,
                                    ))
                                    .small()
                                    .color(MUTED),
                                )
                                .truncate(),
                            );
                            if busy {
                                ui.spinner();
                            }
                        });
                        ui.separator();
                        egui::ScrollArea::vertical()
                            .id_salt("android_smb_list")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let visible: Vec<&RemoteEntry> = smb
                                    .entries
                                    .iter()
                                    .filter(|entry| {
                                        entry.is_dir
                                            || (smb.mode == Mode::Inputs
                                                && is_video(Path::new(&entry.name)))
                                    })
                                    .collect();
                                if visible.is_empty() {
                                    ui.add_space(12.0);
                                    if busy {
                                        ui.label(
                                            egui::RichText::new("Loading folder...").color(MUTED),
                                        );
                                    } else {
                                        let empty = if smb.mode == Mode::OutputDir {
                                            "No folders here"
                                        } else {
                                            "No videos in this folder"
                                        };
                                        ui.label(egui::RichText::new(empty).color(MUTED));
                                        ui.label(
                                            egui::RichText::new(
                                                "Try another folder or share.",
                                            )
                                            .small()
                                            .color(MUTED),
                                        );
                                    }
                                }
                                ui.scope(|ui| {
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    let current_path = smb.path.clone();
                                    for entry in visible {
                                        let row_size =
                                            egui::vec2(ui.available_width(), 56.0);
                                        let remote_path = join_remote(&current_path, &entry.name);
                                        let selected =
                                            !entry.is_dir && smb.selected.contains(&remote_path);
                                        let label = if entry.is_dir {
                                            format!("{}/", entry.name)
                                        } else {
                                            format!(
                                                "{}  ·  {}",
                                                entry.name,
                                                human_size(entry.size)
                                            )
                                        };
                                        let text = if selected {
                                            egui::RichText::new(label)
                                                .color(egui::Color32::WHITE)
                                        } else {
                                            egui::RichText::new(label)
                                        };
                                        let row = ui
                                            .allocate_ui_with_layout(
                                                row_size,
                                                egui::Layout::left_to_right(egui::Align::Center)
                                                    .with_main_align(egui::Align::Min),
                                                |ui| {
                                                    ui.add_enabled(
                                                        !busy,
                                                        egui::Button::new(text)
                                                            .selected(selected)
                                                            .corner_radius(6.0)
                                                            .truncate()
                                                            .min_size(row_size),
                                                    )
                                                },
                                            )
                                            .inner;
                                        if row.clicked() {
                                            if entry.is_dir {
                                                action = Some(UiAction::OpenFolder(remote_path));
                                            } else if smb.mode == Mode::Inputs {
                                                action = Some(UiAction::ToggleFile(remote_path));
                                            }
                                        }
                                    }
                                });
                                ui.add_space(12.0);
                            });
                    });
                }
            }
        }

        let mut repaint = false;
        if let Some(action) = action {
            self.handle_smb_action(action);
            repaint = true;
        }

        if let Some(ready) = self.android.smb.take_ready_inputs() {
            self.android.smb.close();
            self.android.browser = None;
            match ready {
                ReadyInputs::Local(paths) => self.add_paths(paths),
                ReadyInputs::Remote(sources) => self.android_smb_add_sources(sources),
            }
            self.android.tab = Tab::Queue;
            self.error.clear();
            repaint = true;
        }
        if repaint {
            ctx.request_repaint();
        }
    }

    fn handle_smb_action(&mut self, action: UiAction) {
        let smb = &mut self.android.smb;
        match action {
            UiAction::Back => match smb.screen {
                Screen::Connect => smb.close(),
                Screen::Shares => smb.back_to_connect(),
                Screen::Browser => {
                    if smb.download.is_some() {
                        smb.cancel_download();
                    } else {
                        smb.close();
                    }
                }
            },
            UiAction::Connect => match parse_smb_input(&smb.form.server, &smb.form.share) {
                Err(error) => smb.error = error,
                Ok(parsed) => {
                    smb.form.server = parsed.label.clone();
                    if smb.form.share.trim().is_empty() {
                        if let Some(share) = &parsed.share {
                            smb.form.share = share.clone();
                        }
                    }
                    smb.server_label = parsed.label;
                    let auth = SmbAuth {
                        addr: parsed.addr,
                        username: smb.form.username.trim().to_string(),
                        password: smb.form.password.clone(),
                        domain: smb.form.domain.trim().to_string(),
                    };
                    smb.start_connect(auth, parsed.share);
                }
            },
            UiAction::OpenShare(share) => {
                let share = share
                    .trim()
                    .trim_matches(|ch| ch == '/' || ch == '\\')
                    .to_string();
                if share.is_empty() {
                    return;
                }
                smb.form.share = share.clone();
                smb.start_open_share(share);
            }
            UiAction::Up => {
                if let Some(parent) = parent_remote(&smb.path) {
                    smb.start_list_dir(parent);
                }
            }
            UiAction::Shares => smb.open_shares_screen(),
            UiAction::Refresh => {
                let path = smb.path.clone();
                smb.start_list_dir(path);
            }
            UiAction::OpenFolder(path) => smb.start_list_dir(path),
            UiAction::ToggleFile(path) => {
                if let Some(index) = smb.selected.iter().position(|item| item == &path) {
                    smb.selected.remove(index);
                } else {
                    smb.selected.push(path);
                }
            }
            UiAction::ClearSelection => smb.selected.clear(),
            UiAction::Download => {
                let current = smb.path.clone();
                let files: Vec<RemoteFile> = smb
                    .entries
                    .iter()
                    .filter(|entry| !entry.is_dir)
                    .filter_map(|entry| {
                        let path = join_remote(&current, &entry.name);
                        smb.selected
                            .contains(&path)
                            .then_some(RemoteFile { path })
                    })
                    .collect();
                if files.is_empty() {
                    return;
                }
                match smb_download_root() {
                    Some(root) => smb.start_download(root, files),
                    None => {
                        smb.error = "App storage is not available for downloading videos.".into();
                    }
                }
            }
            UiAction::DirectAdd => {
                let sources = smb.selected_sources();
                if !sources.is_empty() {
                    smb.selected.clear();
                    smb.ready_inputs = Some(ReadyInputs::Remote(sources));
                }
            }
            UiAction::CancelDownload => smb.cancel_download(),
            UiAction::UseOutputFolder => {
                let Some(target) = smb.output_target() else {
                    smb.error = "SMB connection expired. Connect again.".into();
                    return;
                };
                smb.output = Some(target);
                smb.close();
                self.output_dir.clear();
                self.android.browser = None;
                self.android.tab = Tab::Settings;
            }
        }
    }
}

impl FpApp {
    pub(crate) fn android_smb_poll(&mut self) {
        self.android.smb.poll_events();
        while let Ok(event) = self.android.smb.upload_rx.try_recv() {
            match event {
                UploadEvent::Progress {
                    job_id,
                    done,
                    total,
                } => {
                    if let Some(item) = self.item_mut(job_id) {
                        if item.status == Status::Uploading {
                            item.progress = if total > 0 {
                                (done as f32 / total as f32).clamp(0.0, 1.0)
                            } else {
                                1.0
                            };
                            item.attempt =
                                format!("Uploading {} of {}", human_size(done), human_size(total));
                        }
                    }
                }
                UploadEvent::Finished { job_id, result } => {
                    let success = result.is_ok();
                    if let Some(item) = self.item_mut(job_id) {
                        if item.status == Status::Uploading {
                            match result {
                                Ok(()) => {
                                    item.status = Status::Done;
                                    item.progress = 1.0;
                                    item.attempt.clear();
                                    if item.message.is_empty() {
                                        item.message = "Uploaded to SMB".into();
                                    } else {
                                        item.message =
                                            format!("{} • Uploaded to SMB", item.message);
                                    }
                                }
                                Err(error) if error == CANCELLED => {
                                    item.status = Status::Cancelled;
                                    item.progress = 0.0;
                                    item.attempt.clear();
                                    item.message = "Upload cancelled".into();
                                }
                                Err(error) => {
                                    item.status = Status::Error;
                                    item.progress = 0.0;
                                    item.attempt.clear();
                                    item.message = error;
                                }
                            }
                        }
                    }
                    if success {
                        if let Some(item) = self.item(job_id) {
                            let _ = fs::remove_file(&item.output);
                        }
                        self.android.smb.uploads.remove(&job_id);
                    }
                }
            }
        }
    }

    pub(crate) fn android_smb_output_display(&self) -> Option<String> {
        self.android
            .smb
            .output
            .as_ref()
            .map(|target| target.display.clone())
    }

    pub(crate) fn android_smb_clear_output(&mut self) {
        self.android.smb.output = None;
    }

    pub(crate) fn android_smb_add_sources(&mut self, sources: Vec<SmbInputSource>) {
        let mut known: HashSet<PathBuf> = self.queue.iter().map(|item| item.input.clone()).collect();
        for source in sources {
            let path = source.display_path();
            if known.insert(path) {
                let id = self.next_id;
                self.next_id += 1;
                self.queue.push(QueueItem::new_remote(source, id));
            }
        }
        self.error.clear();
    }

    pub(crate) fn android_smb_plan_outputs(
        &mut self,
        targets: &[(u64, SizeTarget)],
        has_local_output_dir: bool,
    ) -> Result<HashMap<u64, SmbPlannedOutput>, String> {
        for (id, _) in targets {
            if let Some(request) = self.android.smb.uploads.remove(id) {
                request.cancel.store(true, Ordering::Relaxed);
            }
            let stale = if let Some(item) = self.item_mut(*id) {
                let had_remote = item.remote_output.take().is_some();
                let stale = (had_remote && !item.direct_output).then(|| item.output.clone());
                item.direct_output = false;
                item.direct = item.remote_input.is_some();
                stale
            } else {
                None
            };
            if let Some(path) = stale {
                let _ = fs::remove_file(path);
            }
        }

        let global = self.android.smb.output.clone();
        let direct_option = self.direct_smb;
        let scheduled: HashSet<u64> = targets.iter().map(|(id, _)| *id).collect();
        let mut seen_remote: HashSet<String> = self
            .queue
            .iter()
            .filter(|item| !scheduled.contains(&item.id))
            .filter(|item| {
                matches!(
                    item.status,
                    Status::Queued | Status::Running | Status::Uploading | Status::Paused
                )
            })
            .filter_map(|item| item.remote_output.as_ref().map(|path| path.to_lowercase()))
            .collect();

        let mut pending = Vec::new();
        let mut required_staged = 0u64;
        for (id, target) in targets {
            let Some(item) = self.item(*id) else {
                continue;
            };
            let target_bytes = target.resolve(item.source_bytes);
            let remote_input = item.remote_input.is_some();
            let remote_target = if let Some(global) = &global {
                Some(global.clone())
            } else if let Some(source) = item.remote_input.as_ref() {
                if has_local_output_dir {
                    None
                } else {
                    Some(source.same_folder_target())
                }
            } else {
                None
            };
            if let Some(output_target) = remote_target {
                let Some(file_name) = smb_output_name(&item.input) else {
                    return Err("invalid output file name".into());
                };
                let display = output_target.file_display(&file_name);
                if !seen_remote.insert(display.to_lowercase()) {
                    return Err(format!("two inputs map to the same output: {display}"));
                }
                if !remote_input {
                    required_staged =
                        required_staged.saturating_add(target_bytes.saturating_mul(2));
                }
                pending.push((*id, output_target, file_name, display, remote_input));
            } else if remote_input && storage_too_low(target_bytes.saturating_mul(2)) {
                return Err(
                    "Storage is too low for a local output. Choose an SMB output folder, turn on direct SMB, or free space."
                        .to_string(),
                );
            }
        }

        let low_storage = !pending.is_empty() && storage_too_low(required_staged);
        let needs_outbox = pending
            .iter()
            .any(|(_, _, _, _, remote_input)| !(*remote_input || direct_option || low_storage));
        let outbox = if needs_outbox {
            Some(smb_outbox_dir()?)
        } else {
            None
        };
        let mut planned = HashMap::new();
        for (id, target, file_name, display, remote_input) in pending {
            let direct = remote_input || direct_option || low_storage;
            if direct {
                let direct_target = SmbDirectTarget::new(target, file_name, id);
                planned.insert(
                    id,
                    SmbPlannedOutput {
                        remote_display: display.clone(),
                        direct: true,
                        output: PathBuf::from(&display),
                        staging_upload: None,
                        direct_target: Some(Box::new(direct_target)),
                    },
                );
            } else {
                let outbox = outbox
                    .as_ref()
                    .ok_or_else(|| "App storage is not available for SMB uploads.".to_string())?;
                let staging = outbox.join(format!("staging-{id}-{file_name}"));
                let _ = fs::remove_file(&staging);
                planned.insert(
                    id,
                    SmbPlannedOutput {
                        remote_display: display,
                        direct: false,
                        output: staging.clone(),
                        staging_upload: Some((staging, file_name)),
                        direct_target: None,
                    },
                );
            }
        }
        Ok(planned)
    }

    pub(crate) fn android_smb_register_upload(
        &mut self,
        id: u64,
        file_name: &str,
    ) -> Result<(), String> {
        let target = self
            .android
            .smb
            .output
            .clone()
            .ok_or_else(|| "SMB output folder is no longer selected.".to_string())?;
        self.android.smb.uploads.insert(
            id,
            UploadRequest {
                target,
                file_name: file_name.to_string(),
                cancel: Arc::new(AtomicBool::new(false)),
            },
        );
        Ok(())
    }

    pub(crate) fn android_smb_upload_retry(&self, id: u64) -> bool {
        self.item(id).is_some_and(|item| {
            matches!(item.status, Status::Error | Status::Cancelled)
                && item.remote_output.is_some()
                && item.output.is_file()
        }) && self.android.smb.output.is_some()
            && self.android.smb.uploads.contains_key(&id)
    }

    pub(crate) fn android_smb_retry_upload(&mut self, id: u64) -> Result<(), String> {
        if let Some(item) = self.item_mut(id) {
            item.status = Status::Uploading;
            item.progress = 0.0;
            item.attempt = "Uploading to SMB…".into();
            item.message.clear();
            item.cancel = None;
            item.pause = None;
            item.pause_requested = false;
        }
        self.android_smb_start_upload(id)
    }

    pub(crate) fn android_smb_start_upload(&mut self, id: u64) -> Result<(), String> {
        let local = self
            .item(id)
            .map(|item| item.output.clone())
            .ok_or_else(|| "queue item is missing".to_string())?;
        let smb = &mut self.android.smb;
        let Some(request) = smb.uploads.get_mut(&id) else {
            return Err("Missing SMB upload target.".into());
        };
        request.cancel.store(false, Ordering::Relaxed);
        let cancel = request.cancel.clone();
        let target = request.target.clone();
        let remote_name = request.file_name.clone();
        if smb
            .upload_tx
            .send(UploadCommand::Upload {
                job_id: id,
                target,
                local,
                remote_name,
                cancel,
            })
            .is_err()
        {
            let error = "The SMB uploader stopped unexpectedly.".to_string();
            if let Some(item) = self.item_mut(id) {
                item.status = Status::Error;
                item.message = error.clone();
            }
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn android_smb_cancel_all_uploads(&mut self) {
        for request in self.android.smb.uploads.values() {
            request.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn android_smb_forget_item(&mut self, id: u64) {
        if let Some(request) = self.android.smb.uploads.remove(&id) {
            request.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(item) = self.item(id) {
            if item.remote_output.is_some() && !item.direct_output {
                let _ = fs::remove_file(&item.output);
            }
        }
    }
}

impl SmbRemoteJobInput {
    fn new(source: SmbInputSource) -> Self {
        Self {
            source,
            bridge: None,
        }
    }
}

impl RemoteJobInput for SmbRemoteJobInput {
    fn prepare(&mut self) -> std::result::Result<JobSource, String> {
        self.bridge = None;
        let bridge = SmbBridge::start(
            &self.source.auth,
            &self.source.share,
            &self.source.remote_path,
        )?;
        let url = bridge.url.clone();
        let input_bytes = bridge.size;
        let name = file_name(&self.source.remote_path);
        let media = crate::probe::ffprobe::inspect_url(&url)
            .map_err(|error| format!("Could not read \"{name}\" from SMB: {error:#}"))?;
        self.bridge = Some(bridge);
        Ok(JobSource {
            input: PathBuf::from(url),
            media,
            input_bytes,
        })
    }
}

impl Drop for SmbBridge {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            shutdown.store(true, Ordering::Relaxed);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl SmbBridge {
    fn start(auth: &SmbAuth, share: &str, remote: &str) -> std::result::Result<Self, String> {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = shutdown.clone();
        let auth = auth.clone();
        let share = share.to_string();
        let remote = remote.to_string();
        let token = format!(
            "{:x}-{:x}",
            std::process::id(),
            BRIDGE_ID.fetch_add(1, Ordering::Relaxed)
        );
        let url_token = token.clone();
        let thread = thread::Builder::new()
            .name("smb-bridge".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("Could not start SMB bridge: {error}")));
                        return;
                    }
                };
                let setup = runtime.block_on(async {
                    let mut client = connect_direct_client(&auth).await?;
                    let tree = client
                        .connect_share(&share)
                        .await
                        .map_err(|error| share_error(&share, &error))?;
                    let reader = client.open_file_reader(&tree, &remote).await.map_err(|error| {
                        format!(
                            "Could not open \"{}\" on SMB: {}",
                            file_name(&remote),
                            describe_smb_error(&error)
                        )
                    })?;
                    let size = reader.size();
                    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                        .await
                        .map_err(|error| format!("Could not start local SMB bridge: {error}"))?;
                    let addr = listener
                        .local_addr()
                        .map_err(|error| format!("Could not start local SMB bridge: {error}"))?;
                    let url = format!("http://{addr}/{url_token}");
                    Ok::<_, String>((listener, reader, url, size))
                });
                match setup {
                    Ok((listener, reader, url, size)) => {
                        let _ = ready_tx.send(Ok((url, size)));
                        runtime.block_on(serve_bridge(
                            listener,
                            reader,
                            token,
                            thread_shutdown,
                        ));
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                    }
                }
            })
            .map_err(|error| format!("Could not start SMB bridge thread: {error}"))?;
        match ready_rx.recv() {
            Ok(Ok((url, size))) => Ok(Self {
                url,
                size,
                shutdown: Some(shutdown),
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err("SMB bridge stopped unexpectedly.".into())
            }
        }
    }
}

async fn serve_bridge(
    listener: tokio::net::TcpListener,
    reader: smb2::FileReader,
    token: String,
    shutdown: Arc<AtomicBool>,
) {
    let size = reader.size();
    let reader = Arc::new(reader);
    while !shutdown.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(100), listener.accept()).await {
            Ok(Ok((mut stream, _))) => {
                let reader = Arc::clone(&reader);
                let token = token.clone();
                tokio::spawn(async move {
                    let _ = serve_bridge_connection(&mut stream, &reader, &token, size).await;
                });
            }
            Ok(Err(_)) => break,
            Err(_) => continue,
        }
    }
}

async fn serve_bridge_connection(
    stream: &mut tokio::net::TcpStream,
    reader: &smb2::FileReader,
    expected_token: &str,
    size: u64,
) -> io::Result<()> {
    let mut data = Vec::with_capacity(1024);
    let mut buffer = [0u8; 1024];
    loop {
        if data.len() > 32 * 1024 {
            let _ = send_http_status(stream, "400 Bad Request", "Request too large").await;
            return Ok(());
        }
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        data.extend_from_slice(&buffer[..read]);
        if data.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&data);
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let path = target.split('?').next().unwrap_or("");
    let Some(token) = path.strip_prefix('/') else {
        let _ = send_http_status(stream, "404 Not Found", "Not found").await;
        return Ok(());
    };
    if token != expected_token {
        let _ = send_http_status(stream, "404 Not Found", "Not found").await;
        return Ok(());
    }
    if method != "GET" && method != "HEAD" {
        let _ = send_http_status(stream, "405 Method Not Allowed", "Method not allowed").await;
        return Ok(());
    }
    let mut range_header = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("range") {
                range_header = Some(value.trim().to_string());
            }
        }
    }
    let requested_range = match range_header {
        None => None,
        Some(value) => match parse_byte_range(&value, size) {
            Ok(range) => Some(range),
            Err(()) => {
                let response = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(response.as_bytes()).await?;
                let _ = stream.shutdown().await;
                return Ok(());
            }
        },
    };
    let (start, end, partial) = match requested_range {
        Some((start, end)) => (start, end, true),
        None => (0, size.saturating_sub(1), false),
    };
    let length = if size == 0 {
        0
    } else {
        end.saturating_sub(start).saturating_add(1)
    };
    let status = if partial {
        "206 Partial Content"
    } else {
        "200 OK"
    };
    let mut header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nContent-Length: {length}\r\nConnection: close\r\n"
    );
    if partial {
        header.push_str(&format!("Content-Range: bytes {start}-{end}/{size}\r\n"));
    }
    header.push_str("\r\n");
    stream.write_all(header.as_bytes()).await?;
    if method == "HEAD" || size == 0 {
        let _ = stream.shutdown().await;
        return Ok(());
    }
    let mut position = start;
    while position <= end {
        let want = end
            .saturating_sub(position)
            .saturating_add(1)
            .min(256 * 1024);
        match reader.read_at(position, want).await {
            Ok(chunk) if !chunk.is_empty() => {
                if stream.write_all(&chunk).await.is_err() {
                    break;
                }
                position += chunk.len() as u64;
            }
            _ => break,
        }
    }
    let _ = stream.shutdown().await;
    Ok(())
}

fn parse_byte_range(value: &str, size: u64) -> std::result::Result<(u64, u64), ()> {
    if size == 0 {
        return Err(());
    }
    let value = value.trim();
    let spec = value.strip_prefix("bytes=").ok_or(())?;
    if spec.contains(',') {
        return Err(());
    }
    let (start_text, end_text) = spec.split_once('-').ok_or(())?;
    let start_text = start_text.trim();
    let end_text = end_text.trim();
    if start_text.is_empty() {
        let suffix = end_text.parse::<u64>().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        return Ok((size.saturating_sub(suffix), size - 1));
    }
    let start = start_text.parse::<u64>().map_err(|_| ())?;
    if start >= size {
        return Err(());
    }
    let end = if end_text.is_empty() {
        size - 1
    } else {
        end_text.parse::<u64>().map_err(|_| ())?.min(size - 1)
    };
    if end < start {
        return Err(());
    }
    Ok((start, end))
}

async fn send_http_status(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    body: &str,
) -> io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    let _ = stream.shutdown().await;
    Ok(())
}

fn direct_runtime() -> std::result::Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Could not start SMB I/O: {error}"))
}

async fn connect_direct_client(auth: &SmbAuth) -> std::result::Result<SmbClient, String> {
    let config = ClientConfig {
        addr: auth.addr.clone(),
        username: auth.username.clone(),
        password: auth.password.clone(),
        domain: auth.domain.clone(),
        timeout: SMB_TIMEOUT,
        auto_reconnect: true,
        ..Default::default()
    };
    SmbClient::connect(config)
        .await
        .map_err(|error| connect_error(&auth.addr, &error))
}

impl SmbDirectTarget {
    fn new(target: SmbOutputTarget, file_name: String, job_id: u64) -> Self {
        let muxer = compression::stream_muxer(Path::new(&file_name));
        Self {
            target,
            file_name,
            muxer,
            job_id,
        }
    }

    fn temp_name(&self, attempt: usize) -> String {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        format!(".fp-{}-{}-{stamp}.part", self.job_id, attempt)
    }
}

impl DirectTarget for SmbDirectTarget {
    fn check_ready(&mut self) -> std::result::Result<(), String> {
        let runtime = direct_runtime()?;
        let remote = self.target.remote_path(&self.file_name);
        let display = self.target.file_display(&self.file_name);
        let auth = self.target.auth.clone();
        let share = self.target.share.clone();
        runtime.block_on(async move {
            let mut client = connect_direct_client(&auth).await?;
            let mut tree = client
                .connect_share(&share)
                .await
                .map_err(|error| share_error(&share, &error))?;
            match client.stat(&mut tree, &remote).await {
                Ok(_) => Err(format!(
                    "An output file already exists on SMB: {display}. Remove or rename it, then try again."
                )),
                Err(_) => Ok(()),
            }
        })
    }

    fn begin_attempt(
        &mut self,
        attempt: usize,
    ) -> std::result::Result<Box<dyn DirectWriter>, String> {
        let runtime = direct_runtime()?;
        let temp_name = self.temp_name(attempt);
        let temp_remote = self.target.remote_path(&temp_name);
        let temp_remote_for_open = temp_remote.clone();
        let final_remote = self.target.remote_path(&self.file_name);
        let file_name = self.file_name.clone();
        let display = self.target.file_display(&self.file_name);
        let auth = self.target.auth.clone();
        let share = self.target.share.clone();
        let (client, tree, writer) = runtime.block_on(async move {
            let mut client = connect_direct_client(&auth).await?;
            let tree = client
                .connect_share(&share)
                .await
                .map_err(|error| share_error(&share, &error))?;
            let writer = match client
                .create_file_writer_exclusive(&tree, &temp_remote_for_open)
                .await
            {
                Ok(writer) => writer,
                Err(error) => {
                    let _ = client.delete_file(&tree, &temp_remote_for_open).await;
                    return Err(upload_error(&file_name, &error));
                }
            };
            Ok::<_, String>((client, tree, writer))
        })?;
        Ok(Box::new(SmbDirectWriter {
            runtime,
            client: Some(client),
            tree: Some(tree),
            writer: Some(writer),
            buffer: Vec::with_capacity(DIRECT_WRITE_CHUNK),
            temp_remote,
            final_remote,
            file_name: self.file_name.clone(),
            display,
            bytes: 0,
        }))
    }

    fn muxer(&self) -> &'static str {
        self.muxer
    }
}

impl SmbDirectWriter {
    fn send_buffer(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let data = std::mem::take(&mut self.buffer);
        let result = {
            let writer = self
                .writer
                .as_mut()
                .ok_or_else(|| io::Error::other("SMB output stream is already closed"))?;
            self.runtime.block_on(writer.write_chunk(&data))
        };
        match result {
            Ok(()) => {
                self.bytes = self.bytes.saturating_add(data.len() as u64);
                Ok(())
            }
            Err(error) => {
                self.buffer = data;
                Err(io::Error::other(upload_error(&self.file_name, &error)))
            }
        }
    }

    fn cleanup(&mut self) {
        if let Some(writer) = self.writer.take() {
            let _ = self.runtime.block_on(writer.abort());
        }
        if let (Some(mut client), Some(tree)) = (self.client.take(), self.tree.take()) {
            let remote = self.temp_remote.clone();
            let _ = self.runtime.block_on(client.delete_file(&tree, &remote));
        }
    }
}

impl Write for SmbDirectWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.buffer.extend_from_slice(buf);
        if self.buffer.len() >= DIRECT_WRITE_CHUNK {
            self.send_buffer()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send_buffer()
    }
}

impl DirectWriter for SmbDirectWriter {
    fn abort(self: Box<Self>) {
        let mut this = *self;
        this.buffer.clear();
        this.cleanup();
    }

    fn finish(self: Box<Self>) -> std::result::Result<u64, String> {
        let mut this = *self;
        let result = (|| -> std::result::Result<u64, String> {
            this.send_buffer().map_err(|error| error.to_string())?;
            let writer = this
                .writer
                .take()
                .ok_or_else(|| "SMB output stream is already closed.".to_string())?;
            let confirmed = this
                .runtime
                .block_on(writer.finish())
                .map_err(|error| upload_error(&this.file_name, &error))?;
            let rename = {
                let client = this
                    .client
                    .as_mut()
                    .ok_or_else(|| "SMB connection closed.".to_string())?;
                let tree = this
                    .tree
                    .as_ref()
                    .ok_or_else(|| "SMB share closed.".to_string())?;
                this.runtime
                    .block_on(client.rename(tree, &this.temp_remote, &this.final_remote))
            };
            if let Err(error) = rename {
                if error.kind() == smb2::ErrorKind::AlreadyExists {
                    return Err(format!(
                        "An output file already exists on SMB: {}. Remove or rename it, then try again.",
                        this.display
                    ));
                }
                return Err(upload_error(&this.file_name, &error));
            }
            Ok(confirmed.max(this.bytes))
        })();
        if result.is_err() {
            this.cleanup();
        }
        result
    }
}

fn smb_top_bar(
    ctx: &egui::Context,
    insets: Insets,
    title: &str,
    left_label: &str,
) -> bool {
    let mut clicked = false;
    egui::TopBottomPanel::top("android_smb_top").show(ctx, |ui| {
        ui.add_space(6.0 + insets.top);
        ui.horizontal(|ui| {
            if insets.left > 0.0 {
                ui.add_space(insets.left);
            }
            if ui
                .add(egui::Button::new(left_label).min_size(egui::vec2(0.0, 48.0)))
                .clicked()
            {
                clicked = true;
            }
            ui.label(egui::RichText::new(title).strong().size(18.0));
        });
        ui.add_space(6.0);
    });
    clicked
}

fn smb_busy_row(ui: &mut egui::Ui, label: &str) {
    ui.horizontal(|ui| {
        ui.spinner();
        ui.label(egui::RichText::new(label).color(MUTED));
    });
}

fn smb_error_banner(ui: &mut egui::Ui, message: &str) {
    egui::Frame::NONE
        .fill(ui.visuals().faint_bg_color)
        .corner_radius(8.0)
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.colored_label(DANGER, message);
        });
}

fn form_field(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut String,
    password: bool,
    enabled: bool,
) {
    ui.label(egui::RichText::new(label).small().color(MUTED));
    let mut edit = egui::TextEdit::singleline(value)
        .desired_width(f32::INFINITY)
        .min_size(egui::vec2(0.0, 48.0));
    if password {
        edit = edit.password(true);
    }
    ui.add_enabled(enabled, edit);
    ui.add_space(8.0);
}

struct ParsedSmb {
    addr: String,
    label: String,
    share: Option<String>,
}

fn parse_smb_input(server_input: &str, share_input: &str) -> Result<ParsedSmb, String> {
    let mut server = server_input.trim().to_string();
    if server.is_empty() {
        return Err("Enter the server address.".into());
    }
    let lower = server.to_ascii_lowercase();
    if lower.starts_with("smb://") {
        server = server[6..].to_string();
    } else if server.starts_with("\\\\") || server.starts_with("//") {
        server = server[2..].to_string();
    }
    server = server.replace('\\', "/");
    let server = server.trim_end_matches('/');
    let (host_part, path_part) = match server.split_once('/') {
        Some((host, path)) => (host, Some(path)),
        None => (server, None),
    };
    let host_part = host_part.trim();
    if host_part.is_empty() {
        return Err("Enter the server address.".into());
    }
    let mut share = share_input
        .trim()
        .trim_matches(|ch| ch == '/' || ch == '\\')
        .to_string();
    if share.is_empty() {
        if let Some(path) = path_part {
            if let Some(first) = path
                .trim_matches('/')
                .split('/')
                .find(|part| !part.is_empty())
            {
                share = first.to_string();
            }
        }
    }
    let addr = normalize_server_addr(host_part)?;
    Ok(ParsedSmb {
        addr,
        label: host_part.to_string(),
        share: (!share.is_empty()).then_some(share),
    })
}

fn normalize_server_addr(host: &str) -> Result<String, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("Enter the server address.".into());
    }
    if host.starts_with('[') {
        if let Some(rest) = host.strip_prefix('[') {
            if let Some((address, port)) = rest.split_once("]:") {
                let port = parse_port(port)?;
                return Ok(format!("[{address}]:{port}"));
            }
            if rest.ends_with(']') {
                return Ok(format!("{host}:445"));
            }
        }
        return Err("Enter a valid IPv6 address, like [fd00::1].".into());
    }
    let colons = host.chars().filter(|&ch| ch == ':').count();
    if colons == 0 {
        return Ok(format!("{host}:445"));
    }
    if colons == 1 {
        let (name, port) = host.split_once(':').unwrap_or((host, ""));
        let name = name.trim();
        if name.is_empty() {
            return Err("Enter the server address.".into());
        }
        let port = if port.trim().is_empty() {
            445
        } else {
            parse_port(port.trim())?
        };
        return Ok(format!("{name}:{port}"));
    }
    if host
        .chars()
        .all(|ch| ch.is_ascii_hexdigit() || ch == ':' || ch == '.')
    {
        return Ok(format!("[{host}]:445"));
    }
    Err("Enter a server like 192.168.1.10, nas.local, or nas.local:445.".into())
}

fn parse_port(text: &str) -> Result<u16, String> {
    let port: u32 = text
        .parse()
        .map_err(|_| "Port must be a number.".to_string())?;
    if port == 0 || port > 65535 {
        return Err("Port must be between 1 and 65535.".into());
    }
    Ok(port as u16)
}

fn join_remote(current: &str, name: &str) -> String {
    if current.is_empty() {
        name.to_string()
    } else {
        format!("{current}/{name}")
    }
}

fn parent_remote(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    if parts.is_empty() {
        Some(String::new())
    } else {
        Some(parts.join("/"))
    }
}

fn remote_display(server: &str, share: &str, path: &str) -> String {
    let mut text = format!("smb://{server}/{share}");
    if !path.is_empty() {
        text.push('/');
        text.push_str(path);
    }
    text
}

fn file_name(remote: &str) -> String {
    remote.rsplit('/').next().unwrap_or(remote).to_string()
}

fn smb_download_root() -> Option<PathBuf> {
    let base = dirs().external.as_ref().or(dirs().internal.as_ref())?;
    let root = base.join("smb");
    fs::create_dir_all(&root).ok()?;
    Some(root)
}

fn smb_outbox_dir() -> Result<PathBuf, String> {
    let base = dirs()
        .external
        .as_ref()
        .or(dirs().internal.as_ref())
        .ok_or_else(|| "App storage is not available for SMB uploads.".to_string())?;
    let root = base.join("smb-outbox");
    fs::create_dir_all(&root)
        .map_err(|error| format!("Could not create app storage folder: {error}"))?;
    Ok(root)
}

fn smb_output_name(input: &Path) -> Option<String> {
    crate::planner::compression::output_path(input)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

fn safe_component(name: &str) -> String {
    let mut result = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch == '/' || ch == '\\' || ch == '\0' || ch.is_control() || ch == ':' {
            result.push('_');
        } else {
            result.push(ch);
        }
    }
    let trimmed = result.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "_".to_string()
    } else {
        trimmed.to_string()
    }
}

fn local_download_path(root: &Path, addr: &str, share: &str, remote: &str) -> PathBuf {
    let mut path = root
        .join(safe_component(addr))
        .join(safe_component(share));
    for part in remote.split('/').filter(|part| !part.is_empty()) {
        path.push(safe_component(part));
    }
    path
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

fn spawn_worker() -> (Sender<SmbCommand>, Receiver<SmbEvent>) {
    let (command_tx, command_rx) = mpsc::channel::<SmbCommand>();
    let (event_tx, event_rx) = mpsc::channel::<SmbEvent>();
    let _ = thread::Builder::new()
        .name("smb-worker".into())
        .spawn(move || worker(command_rx, event_tx));
    (command_tx, event_rx)
}

fn worker(command_rx: Receiver<SmbCommand>, event_tx: Sender<SmbEvent>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            while let Ok(command) = command_rx.recv() {
                reply_worker_error(command, &event_tx);
            }
            return;
        }
    };
    let mut session: Option<WorkerSession> = None;
    while let Ok(command) = command_rx.recv() {
        match command {
            SmbCommand::Connect { id, config, share } => {
                let result =
                    runtime.block_on(connect_command(&config, share.as_deref(), &mut session));
                let _ = event_tx.send(SmbEvent::Connected { id, result });
            }
            SmbCommand::ListShares { id } => {
                let result = runtime.block_on(list_shares_command(&mut session));
                let _ = event_tx.send(SmbEvent::Shares { id, result });
            }
            SmbCommand::OpenShare { id, share, path } => {
                let result =
                    runtime.block_on(open_share_entries(&mut session, &share, &path));
                let _ = event_tx.send(SmbEvent::Directory {
                    id,
                    share,
                    path,
                    result,
                });
            }
            SmbCommand::ListDir { id, path } => {
                let result = runtime.block_on(list_dir_entries(&mut session, &path));
                let share = session
                    .as_ref()
                    .and_then(|session| session.share.clone())
                    .unwrap_or_default();
                let _ = event_tx.send(SmbEvent::Directory {
                    id,
                    share,
                    path,
                    result,
                });
            }
            SmbCommand::Download {
                id,
                dest_root,
                files,
                cancel,
            } => {
                let result = runtime.block_on(download_command(
                    &mut session,
                    &dest_root,
                    &files,
                    &cancel,
                    id,
                    &event_tx,
                ));
                let _ = event_tx.send(SmbEvent::Downloaded { id, result });
            }
            SmbCommand::Disconnect => session = None,
        }
    }
}

fn reply_worker_error(command: SmbCommand, event_tx: &Sender<SmbEvent>) {
    let message = || "Could not start the SMB client.".to_string();
    match command {
        SmbCommand::Connect { id, .. } => {
            let _ = event_tx.send(SmbEvent::Connected {
                id,
                result: Err(message()),
            });
        }
        SmbCommand::ListShares { id } => {
            let _ = event_tx.send(SmbEvent::Shares {
                id,
                result: Err(message()),
            });
        }
        SmbCommand::OpenShare { id, share, path } => {
            let _ = event_tx.send(SmbEvent::Directory {
                id,
                share,
                path,
                result: Err(message()),
            });
        }
        SmbCommand::ListDir { id, path } => {
            let _ = event_tx.send(SmbEvent::Directory {
                id,
                share: String::new(),
                path,
                result: Err(message()),
            });
        }
        SmbCommand::Download { id, .. } => {
            let _ = event_tx.send(SmbEvent::Downloaded {
                id,
                result: Err(message()),
            });
        }
        SmbCommand::Disconnect => {}
    }
}

async fn connect_command(
    config: &SmbAuth,
    share: Option<&str>,
    session_slot: &mut Option<WorkerSession>,
) -> Result<ConnectOutcome, String> {
    let client_config = ClientConfig {
        addr: config.addr.clone(),
        username: config.username.clone(),
        password: config.password.clone(),
        domain: config.domain.clone(),
        timeout: SMB_TIMEOUT,
        auto_reconnect: true,
        ..Default::default()
    };
    let client = SmbClient::connect(client_config)
        .await
        .map_err(|error| connect_error(&config.addr, &error))?;
    *session_slot = Some(WorkerSession {
        config: config.clone(),
        client,
        share: None,
        tree: None,
    });
    if let Some(share) = share {
        match open_share_entries(session_slot, share, "").await {
            Ok(entries) => Ok(ConnectOutcome::Entries {
                share: share.to_string(),
                path: String::new(),
                entries,
            }),
            Err(error) => {
                *session_slot = None;
                Err(error)
            }
        }
    } else {
        let session = session_slot
            .as_mut()
            .ok_or_else(|| "Not connected to an SMB server.".to_string())?;
        match session.client.list_shares().await {
            Ok(shares) => Ok(ConnectOutcome::Shares(
                shares
                    .into_iter()
                    .map(|share| RemoteShare {
                        name: share.name,
                        comment: share.comment,
                    })
                    .collect(),
            )),
            Err(error) => Ok(ConnectOutcome::ShareListError(share_list_error(&error))),
        }
    }
}

async fn list_shares_command(
    session_slot: &mut Option<WorkerSession>,
) -> Result<Vec<RemoteShare>, String> {
    let session = session_slot
        .as_mut()
        .ok_or_else(|| "Not connected to an SMB server.".to_string())?;
    session
        .client
        .list_shares()
        .await
        .map(|shares| {
            shares
                .into_iter()
                .map(|share| RemoteShare {
                    name: share.name,
                    comment: share.comment,
                })
                .collect()
        })
        .map_err(|error| share_list_error(&error))
}

async fn open_share_entries(
    session_slot: &mut Option<WorkerSession>,
    share: &str,
    path: &str,
) -> Result<Vec<RemoteEntry>, String> {
    let session = session_slot
        .as_mut()
        .ok_or_else(|| "Not connected to an SMB server.".to_string())?;
    let mut tree = session
        .client
        .connect_share(share)
        .await
        .map_err(|error| share_error(share, &error))?;
    let entries = match session.client.list_directory(&mut tree, path).await {
        Ok(entries) => filter_entries(entries),
        Err(error) => {
            let _ = session.client.disconnect_share(&tree).await;
            return Err(directory_error(path, &error));
        }
    };
    session.tree = Some(tree);
    session.share = Some(share.to_string());
    Ok(entries)
}

async fn list_dir_entries(
    session_slot: &mut Option<WorkerSession>,
    path: &str,
) -> Result<Vec<RemoteEntry>, String> {
    let session = session_slot
        .as_mut()
        .ok_or_else(|| "Not connected to an SMB server.".to_string())?;
    let WorkerSession { client, tree, .. } = session;
    let tree = tree
        .as_mut()
        .ok_or_else(|| "No share is open.".to_string())?;
    let entries = client
        .list_directory(tree, path)
        .await
        .map_err(|error| directory_error(path, &error))?;
    Ok(filter_entries(entries))
}

async fn download_command(
    session_slot: &mut Option<WorkerSession>,
    dest_root: &Path,
    files: &[RemoteFile],
    cancel: &Arc<AtomicBool>,
    id: u64,
    event_tx: &Sender<SmbEvent>,
) -> Result<Vec<PathBuf>, String> {
    let session = session_slot
        .as_mut()
        .ok_or_else(|| "Not connected to an SMB server.".to_string())?;
    let share = session
        .share
        .clone()
        .ok_or_else(|| "No share is open.".to_string())?;
    let addr = session.config.addr.clone();
    let count = files.len();
    let mut outputs = Vec::with_capacity(count);
    for (index, file) in files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        let dest = local_download_path(dest_root, &addr, &share, &file.path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("Could not create app storage folder: {error}"))?;
        }
        let part = part_path(&dest);
        let _ = fs::remove_file(&part);
        let result = download_one(
            session, &file.path, &part, id, index, count, event_tx, cancel,
        )
        .await;
        match result {
            Ok(()) => {
                if let Err(error) = fs::rename(&part, &dest) {
                    let _ = fs::remove_file(&part);
                    return Err(format!(
                        "Could not save \"{}\" to app storage: {error}",
                        file_name(&file.path)
                    ));
                }
                outputs.push(dest);
            }
            Err(error) => {
                let _ = fs::remove_file(&part);
                return Err(error);
            }
        }
    }
    Ok(outputs)
}

async fn download_one(
    session: &mut WorkerSession,
    remote: &str,
    part: &Path,
    id: u64,
    index: usize,
    count: usize,
    event_tx: &Sender<SmbEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let name = file_name(remote);
    let WorkerSession { client, tree, .. } = session;
    let tree = tree
        .as_mut()
        .ok_or_else(|| "No share is open.".to_string())?;
    let mut download = client
        .download(tree, remote)
        .await
        .map_err(|error| download_error(remote, &error))?;
    let total = download.size();
    let _ = event_tx.send(SmbEvent::DownloadProgress {
        id,
        index,
        count,
        name: name.clone(),
        done: 0,
        total,
    });
    let mut file = File::create(part)
        .map_err(|error| format!("Could not create local file for \"{name}\": {error}"))?;
    let mut done = 0u64;
    let mut last_emit = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        match download.next_chunk().await {
            None => break,
            Some(Ok(chunk)) => {
                if let Err(error) = file.write_all(&chunk) {
                    return Err(format!(
                        "Could not save \"{name}\" to app storage: {error}"
                    ));
                }
                done += chunk.len() as u64;
                if last_emit.elapsed() >= PROGRESS_INTERVAL {
                    let _ = event_tx.send(SmbEvent::DownloadProgress {
                        id,
                        index,
                        count,
                        name: name.clone(),
                        done,
                        total,
                    });
                    last_emit = Instant::now();
                }
            }
            Some(Err(error)) => return Err(download_error(remote, &error)),
        }
    }
    let _ = event_tx.send(SmbEvent::DownloadProgress {
        id,
        index,
        count,
        name,
        done,
        total: total.max(done),
    });
    Ok(())
}

fn filter_entries(entries: Vec<DirectoryEntry>) -> Vec<RemoteEntry> {
    let mut filtered: Vec<RemoteEntry> = entries
        .into_iter()
        .filter_map(|entry| {
            let name = entry.name;
            if name.is_empty() || name == "." || name == ".." {
                return None;
            }
            Some(RemoteEntry {
                name,
                is_dir: entry.is_directory,
                size: entry.size,
            })
        })
        .collect();
    filtered.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    filtered
}

fn describe_smb_error(error: &smb2::Error) -> String {
    let text = error.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("authentication failed")
        || lower.contains("logon_failure")
        || lower.contains("logon failure")
        || lower.contains("wrong password")
    {
        return "Sign-in failed. Check the username, password, and domain.".into();
    }
    if lower.contains("guest") && lower.contains("refus") {
        return "The server refused guest access. Enter a username and password.".into();
    }
    if lower.contains("signature") {
        return "The server reply could not be verified securely.".into();
    }
    if lower.contains("bad_network_name")
        || lower.contains("bad network name")
        || lower.contains("network name not found")
    {
        return "Share not found or unavailable.".into();
    }
    if lower.contains("object_name_not_found")
        || lower.contains("object name not found")
        || lower.contains("no such file")
    {
        return "The file or folder no longer exists on the server.".into();
    }
    if lower.contains("access_denied")
        || lower.contains("access denied")
        || lower.contains("permission")
    {
        return "Access was denied by the server.".into();
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "The server took too long to respond.".into();
    }
    if lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("network is unreachable")
        || lower.contains("no route to host")
        || lower.contains("failed to connect")
        || lower.contains("could not connect")
        || lower.contains("address(es) tried")
        || lower.contains("disconnected from server")
        || lower.contains("dns error")
        || lower.contains("name or service not known")
        || lower.contains("could not find")
        || lower.contains("failed to lookup")
        || lower.contains("resolve")
    {
        return "Could not reach the server. Check the address, port, and Wi-Fi.".into();
    }
    if text.is_empty() {
        "Unknown SMB error.".into()
    } else {
        text
    }
}

fn connect_error(addr: &str, error: &smb2::Error) -> String {
    let detail = describe_smb_error(error);
    if detail.starts_with("Could not reach")
        || detail.starts_with("Sign-in failed")
        || detail.starts_with("The server refused guest")
    {
        detail
    } else {
        format!("Could not connect to {addr}: {detail}")
    }
}

fn share_list_error(error: &smb2::Error) -> String {
    let detail = describe_smb_error(error);
    if detail.starts_with("Could not reach") {
        detail
    } else {
        format!("Could not list shares ({detail}). Enter the share name below.")
    }
}

fn share_error(share: &str, error: &smb2::Error) -> String {
    let detail = describe_smb_error(error);
    if detail.starts_with("Could not reach")
        || detail.starts_with("Sign-in failed")
        || detail.starts_with("The server refused guest")
    {
        detail
    } else if detail == "Share not found or unavailable." {
        format!("Could not open share \"{share}\". Check the share name and permissions.")
    } else {
        format!("Could not open share \"{share}\": {detail}")
    }
}

fn directory_error(path: &str, error: &smb2::Error) -> String {
    let detail = describe_smb_error(error);
    let label = if path.is_empty() { "root" } else { path };
    if detail == "The file or folder no longer exists on the server." {
        format!("Could not open \"{label}\": the folder no longer exists on the server.")
    } else if detail.starts_with("Could not reach") {
        detail
    } else {
        format!("Could not open \"{label}\": {detail}")
    }
}

fn download_error(remote: &str, error: &smb2::Error) -> String {
    let name = file_name(remote);
    let detail = describe_smb_error(error);
    if detail == "The file or folder no longer exists on the server." {
        format!("Could not download \"{name}\": the file no longer exists on the server.")
    } else if detail.starts_with("Could not reach") {
        format!("Lost connection while downloading \"{name}\". Check Wi-Fi and try again.")
    } else if detail.starts_with("Sign-in failed")
        || detail.starts_with("The server refused guest")
    {
        detail
    } else {
        format!("Could not download \"{name}\": {detail}")
    }
}

fn upload_error(name: &str, error: &smb2::Error) -> String {
    let detail = describe_smb_error(error);
    let lower = error.to_string().to_ascii_lowercase();
    if lower.contains("already exists")
        || lower.contains("already_exists")
        || lower.contains("collision")
    {
        format!(
            "A file named \"{name}\" already exists in the SMB output folder. Remove or rename it, then try again."
        )
    } else if detail == "The file or folder no longer exists on the server." {
        "The SMB output folder no longer exists. Choose it again.".to_string()
    } else if detail.starts_with("Could not reach") {
        format!("Lost connection while uploading \"{name}\". Check Wi-Fi and try again.")
    } else if detail == "Access was denied by the server." {
        format!("The SMB server denied permission to write \"{name}\".")
    } else if detail.starts_with("Sign-in failed")
        || detail.starts_with("The server refused guest")
    {
        detail
    } else {
        format!("Could not upload \"{name}\": {detail}")
    }
}

fn spawn_upload_worker() -> (Sender<UploadCommand>, Receiver<UploadEvent>) {
    let (command_tx, command_rx) = mpsc::channel::<UploadCommand>();
    let (event_tx, event_rx) = mpsc::channel::<UploadEvent>();
    let _ = thread::Builder::new()
        .name("smb-upload".into())
        .spawn(move || upload_worker(command_rx, event_tx));
    (command_tx, event_rx)
}

fn upload_worker(command_rx: Receiver<UploadCommand>, event_tx: Sender<UploadEvent>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            while let Ok(UploadCommand::Upload { job_id, .. }) = command_rx.recv() {
                let _ = event_tx.send(UploadEvent::Finished {
                    job_id,
                    result: Err("Could not start the SMB uploader.".to_string()),
                });
            }
            return;
        }
    };
    let mut session: Option<UploadSession> = None;
    while let Ok(UploadCommand::Upload {
        job_id,
        target,
        local,
        remote_name,
        cancel,
    }) = command_rx.recv()
    {
        if cancel.load(Ordering::Relaxed) {
            let _ = event_tx.send(UploadEvent::Finished {
                job_id,
                result: Err(CANCELLED.to_string()),
            });
            continue;
        }
        let result = runtime.block_on(upload_one(
            &mut session,
            &target,
            &local,
            &remote_name,
            &cancel,
            job_id,
            &event_tx,
        ));
        let _ = event_tx.send(UploadEvent::Finished { job_id, result });
    }
}

async fn ensure_upload_session<'a>(
    session_slot: &'a mut Option<UploadSession>,
    target: &SmbOutputTarget,
) -> Result<&'a mut UploadSession, String> {
    let same_auth = session_slot.as_ref().is_some_and(|session| {
        session.auth.addr == target.auth.addr
            && session.auth.username == target.auth.username
            && session.auth.domain == target.auth.domain
            && session.auth.password == target.auth.password
    });
    if !same_auth {
        let client_config = ClientConfig {
            addr: target.auth.addr.clone(),
            username: target.auth.username.clone(),
            password: target.auth.password.clone(),
            domain: target.auth.domain.clone(),
            timeout: SMB_TIMEOUT,
            auto_reconnect: true,
            ..Default::default()
        };
        let mut client = SmbClient::connect(client_config)
            .await
            .map_err(|error| connect_error(&target.auth.addr, &error))?;
        let tree = client
            .connect_share(&target.share)
            .await
            .map_err(|error| share_error(&target.share, &error))?;
        *session_slot = Some(UploadSession {
            auth: target.auth.clone(),
            client,
            tree,
            share: target.share.clone(),
        });
        return Ok(session_slot.as_mut().unwrap());
    }
    let session = session_slot.as_mut().unwrap();
    if session.share != target.share {
        let tree = session
            .client
            .connect_share(&target.share)
            .await
            .map_err(|error| share_error(&target.share, &error))?;
        session.tree = tree;
        session.share = target.share.clone();
    }
    Ok(session_slot.as_mut().unwrap())
}

#[allow(clippy::too_many_arguments)]
async fn upload_one(
    session_slot: &mut Option<UploadSession>,
    target: &SmbOutputTarget,
    local: &Path,
    remote_name: &str,
    cancel: &Arc<AtomicBool>,
    job_id: u64,
    event_tx: &Sender<UploadEvent>,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.to_string());
    }
    let remote = target.remote_path(remote_name);
    let session = ensure_upload_session(session_slot, target).await?;
    let UploadSession { client, tree, .. } = session;
    let mut file = File::open(local)
        .map_err(|error| format!("Could not read compressed file \"{remote_name}\": {error}"))?;
    let total = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    let _ = event_tx.send(UploadEvent::Progress {
        job_id,
        done: 0,
        total,
    });
    let mut writer = client
        .create_file_writer_exclusive(tree, &remote)
        .await
        .map_err(|error| upload_error(remote_name, &error))?;
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut sent = 0u64;
    let mut last_emit = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = writer.abort().await;
            let _ = client.delete_file(tree, &remote).await;
            return Err(CANCELLED.to_string());
        }
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => {
                let _ = writer.abort().await;
                let _ = client.delete_file(tree, &remote).await;
                return Err(format!(
                    "Could not read compressed file \"{remote_name}\": {error}"
                ));
            }
        };
        if let Err(error) = writer.write_chunk(&buffer[..read]).await {
            let _ = writer.abort().await;
            let _ = client.delete_file(tree, &remote).await;
            return Err(upload_error(remote_name, &error));
        }
        sent += read as u64;
        if last_emit.elapsed() >= PROGRESS_INTERVAL {
            let _ = event_tx.send(UploadEvent::Progress {
                job_id,
                done: sent,
                total,
            });
            last_emit = Instant::now();
        }
    }
    if let Err(error) = writer.finish().await {
        let _ = client.delete_file(tree, &remote).await;
        return Err(upload_error(remote_name, &error));
    }
    let _ = event_tx.send(UploadEvent::Progress {
        job_id,
        done: total.max(sent),
        total: total.max(sent),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_server_inputs() {
        let parsed = parse_smb_input("nas.local", "").unwrap();
        assert_eq!(parsed.addr, "nas.local:445");
        assert_eq!(parsed.label, "nas.local");
        assert_eq!(parsed.share, None);

        let parsed = parse_smb_input("smb://nas.local/Videos", "").unwrap();
        assert_eq!(parsed.addr, "nas.local:445");
        assert_eq!(parsed.share.as_deref(), Some("Videos"));

        let parsed = parse_smb_input("\\\\192.168.1.10\\Photos", "").unwrap();
        assert_eq!(parsed.addr, "192.168.1.10:445");
        assert_eq!(parsed.share.as_deref(), Some("Photos"));

        let parsed = parse_smb_input("192.168.1.10:1445", "Movies").unwrap();
        assert_eq!(parsed.addr, "192.168.1.10:1445");
        assert_eq!(parsed.share.as_deref(), Some("Movies"));
    }

    #[test]
    fn sanitizes_download_paths() {
        let root = Path::new("/tmp/smb");
        let path = local_download_path(root, "nas.local:445", "Videos", "a/../b/clip:1.mp4");
        assert_eq!(
            path,
            root.join("nas.local_445")
                .join("Videos")
                .join("a")
                .join("_")
                .join("b")
                .join("clip_1.mp4")
        );
    }
}
