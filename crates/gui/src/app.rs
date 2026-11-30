//! Application state and UI.
//!
//! Every disk operation runs on a worker thread and reports back through a
//! channel ([`Msg`]); the UI thread only renders state. While an extend or
//! recover runs, the window refuses to close.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui::{self, Color32, RichText};
use exfat_app::disks::{DiskEntry, PartEntry, list_disks};
use exfat_app::format::{human, parse_size};
use exfat_app::ops::{
    self, Event, ExtendError, ExtendOptions, ExtendOutcome, JournalSummary, Preview, PreviewKind, RecoverOutcome,
    SizeSpec,
};
use exfat_app::target::TargetSpec;
use exfat_core::grow::{GrowKind, Stage};

use crate::diskmap::disk_map;

#[derive(Clone, Debug, PartialEq)]
struct PreviewKey {
    spec: TargetSpec,
    size: SizeSpec,
}

struct Failure {
    message: String,
    journal: Option<PathBuf>,
}

enum Msg {
    Disks(Result<Vec<DiskEntry>, String>),
    Preview(PreviewKey, Result<Preview, String>),
    Progress(Event),
    Extended(PreviewKey, Result<ExtendOutcome, Failure>),
    JournalInfo(Result<JournalSummary, String>),
    Recovered(Result<RecoverOutcome, String>),
    Panicked(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Disks,
    Preview,
    Extend,
    Recover,
    Journal,
}

impl JobKind {
    /// Jobs that write to the disk; the window must not close during them.
    fn critical(self) -> bool {
        matches!(self, JobKind::Extend | JobKind::Recover)
    }
}

struct Busy {
    kind: JobKind,
    title: String,
    progress: Option<(u64, u64, Stage, String)>,
}

enum Outcome {
    Success(String),
    Failure { message: String, journal: Option<PathBuf>, spec: TargetSpec },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Disks,
    Image,
}

struct Confirm {
    key: PreviewKey,
    expected_bytes: u64,
    backed_up: bool,
    force_dismount: bool,
}

pub struct App {
    ctx: egui::Context,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    elevated: bool,
    mode: Mode,
    disks: Option<Result<Vec<DiskEntry>, String>>,
    selected: Option<(u32, u32)>,
    image_path: String,
    image_offset: String,
    size_max: bool,
    size_text: String,
    journal_path: String,
    preview: Option<(PreviewKey, Result<Preview, String>)>,
    confirm: Option<Confirm>,
    busy: Option<Busy>,
    close_warning: bool,
    outcome: Option<Outcome>,
    recover_path: String,
    journal_info: Option<Result<JournalSummary, String>>,
    log: Vec<String>,
}

fn default_journal_path() -> String {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    PathBuf::from(base).join("partition-manager").join("journals").join(format!("extend-{secs}.jnl")).to_string_lossy().into_owned()
}

fn demo_disks() -> Vec<DiskEntry> {
    const M: u64 = 1 << 20;
    let part = |number, start: u64, length: u64, fs, label: &str, free_after, mount: &str| PartEntry {
        number,
        start,
        length,
        fs,
        type_label: label.into(),
        free_after,
        mount_points: if mount.is_empty() { vec![] } else { vec![mount.into()] },
        logical: false,
    };
    vec![
        DiskEntry {
            number: 0,
            size: 476 * 1024 * M,
            sector_size: 512,
            style: "GPT",
            partitions: vec![
                part(1, M, 100 * M, "FAT32", "GPT EFI", 0, ""),
                part(2, 101 * M, 16 * M, "-", "GPT MSR", 0, ""),
                part(3, 117 * M, 475 * 1024 * M, "NTFS", "GPT basic data", 0, "C:\\"),
            ],
        },
        DiskEntry {
            number: 1,
            size: 1863 * 1024 * M,
            sector_size: 4096,
            style: "GPT",
            partitions: vec![
                part(1, 17 * 1024, 16 * M, "-", "GPT MSR", 0, ""),
                part(2, 17 * M, 600 * 1024 * M, "exFAT", "GPT basic data", 1262 * 1024 * M, "E:\\"),
            ],
        },
    ]
}

const OK_GREEN: Color32 = Color32::from_rgb(40, 160, 70);
const WARN_ORANGE: Color32 = Color32::from_rgb(220, 140, 30);
const ERR_RED: Color32 = Color32::from_rgb(210, 60, 60);

impl App {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = channel();
        let elevated = exfat_win::elevation::is_elevated();
        let mut app = Self {
            ctx,
            tx,
            rx,
            elevated,
            mode: if elevated { Mode::Disks } else { Mode::Image },
            disks: None,
            selected: None,
            image_path: String::new(),
            image_offset: "0".into(),
            size_max: true,
            size_text: String::new(),
            journal_path: default_journal_path(),
            preview: None,
            confirm: None,
            busy: None,
            close_warning: false,
            outcome: None,
            recover_path: String::new(),
            journal_info: None,
            log: Vec::new(),
        };
        // `--image <path>` opens an image file directly.
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--image")
            && let Some(path) = args.get(i + 1)
        {
            app.mode = Mode::Image;
            app.image_path = path.clone();
            app.request_preview();
        } else if cfg!(debug_assertions) && args.iter().any(|a| a == "--demo-disks") {
            // Development aid: render a fake inventory without admin rights.
            app.elevated = true;
            app.mode = Mode::Disks;
            app.disks = Some(Ok(demo_disks()));
            app.selected = Some((1, 2));
        } else if elevated {
            app.load_disks();
        }
        app
    }

    // ---- jobs ----

    fn spawn(&mut self, kind: JobKind, title: &str, job: impl FnOnce(&dyn Fn(Msg)) -> Msg + Send + 'static) {
        self.busy = Some(Busy { kind, title: title.into(), progress: None });
        self.close_warning = false;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let send = |m: Msg| {
                let _ = tx.send(m);
                ctx.request_repaint();
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&send)));
            match result {
                Ok(m) => send(m),
                Err(p) => {
                    let what = p
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_default();
                    send(Msg::Panicked(what))
                }
            }
        });
    }

    fn load_disks(&mut self) {
        self.spawn(JobKind::Disks, "디스크 목록을 읽는 중", |_| Msg::Disks(list_disks().map_err(|e| format!("{e:#}"))));
    }

    fn current_spec(&self) -> Option<TargetSpec> {
        match self.mode {
            Mode::Disks => self.selected.map(|(disk, part)| TargetSpec::Disk { disk, part }),
            Mode::Image => {
                let path = self.image_path.trim().trim_matches('"');
                if path.is_empty() {
                    return None;
                }
                Some(TargetSpec::Image { path: PathBuf::from(path), offset: self.image_offset.trim().parse().unwrap_or(0) })
            }
        }
    }

    fn size_spec(&self) -> Result<SizeSpec, String> {
        if self.size_max {
            return Ok(SizeSpec::Max);
        }
        parse_size(&self.size_text).map(SizeSpec::Bytes).map_err(|_| "크기를 예: 64G, 500M 처럼 입력하세요".to_string())
    }

    fn current_key(&self) -> Option<PreviewKey> {
        Some(PreviewKey { spec: self.current_spec()?, size: self.size_spec().ok()? })
    }

    fn request_preview(&mut self) {
        let Some(spec) = self.current_spec() else { return };
        let size = match self.size_spec() {
            Ok(s) => s,
            Err(e) => {
                self.preview = Some((PreviewKey { spec, size: SizeSpec::Max }, Err(e)));
                return;
            }
        };
        let key = PreviewKey { spec, size };
        self.spawn(JobKind::Preview, "확장 계획을 계산하는 중", move |_| {
            let r = ops::preview(&key.spec, key.size).map_err(|e| format!("{e:#}"));
            Msg::Preview(key, r)
        });
    }

    fn start_extend(&mut self, c: Confirm) {
        let journal = PathBuf::from(self.journal_path.trim().trim_matches('"'));
        self.outcome = None;
        self.log.push(format!("확장 시작: {} → 저널 {}", c.key.spec.cli_args(), journal.display()));
        let Confirm { key, expected_bytes, force_dismount, .. } = c;
        self.spawn(JobKind::Extend, "볼륨을 확장하는 중", move |send| {
            let opts = ExtendOptions { size: key.size, journal, force_dismount, fault: None };
            let result = (|| -> anyhow::Result<ExtendOutcome> {
                send(Msg::Progress(Event::Message("볼륨을 잠그고 계획을 다시 확인하는 중".into())));
                let prepared = ops::prepare_extend(&key.spec, &opts)?;
                if prepared.preview.new_volume_bytes() != expected_bytes {
                    anyhow::bail!("미리보기 이후 디스크 상태가 바뀌었습니다. 아무것도 쓰지 않았습니다. 계획을 다시 확인하세요.");
                }
                prepared.run(&mut |e| send(Msg::Progress(e)))
            })();
            let result = result.map_err(|e| Failure {
                message: format!("{e:#}"),
                journal: e.downcast_ref::<ExtendError>().and_then(|x| x.journal.clone()),
            });
            Msg::Extended(key, result)
        });
    }

    fn start_recover(&mut self, spec: TargetSpec, journal: PathBuf) {
        self.outcome = None;
        self.log.push(format!("복구 시작: {} ← 저널 {}", spec.cli_args(), journal.display()));
        self.spawn(JobKind::Recover, "볼륨을 복구하는 중", move |send| {
            let r = ops::recover(&spec, &journal, false, &mut |e| send(Msg::Progress(e))).map_err(|e| format!("{e:#}"));
            Msg::Recovered(r)
        });
    }

    fn inspect_journal(&mut self) {
        let path = PathBuf::from(self.recover_path.trim().trim_matches('"'));
        self.spawn(JobKind::Journal, "저널을 읽는 중", move |_| {
            Msg::JournalInfo(ops::inspect_journal(&path).map_err(|e| format!("{e:#}")))
        });
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::Progress(Event::Message(s)) => self.log.push(s),
            Msg::Progress(Event::Progress { done, total, stage, what }) => {
                if let Some(b) = &mut self.busy {
                    b.progress = Some((done, total, stage, what));
                }
            }
            Msg::Disks(r) => {
                self.busy = None;
                if let (Ok(disks), Some((d, p))) = (&r, self.selected)
                    && !disks.iter().any(|x| x.number == d && x.partitions.iter().any(|y| y.number == p))
                {
                    self.selected = None;
                }
                self.disks = Some(r);
            }
            Msg::Preview(key, r) => {
                self.busy = None;
                self.preview = Some((key, r));
            }
            Msg::Extended(key, r) => {
                self.busy = None;
                self.preview = None;
                self.journal_path = default_journal_path();
                match r {
                    Ok(o) => {
                        let msg = format!(
                            "완료: 볼륨이 {}로 확장되었습니다{}.",
                            human(o.volume_bytes),
                            if o.partition_extended { " (파티션 포함)" } else { "" }
                        );
                        self.log.push(msg.clone());
                        self.outcome = Some(Outcome::Success(msg));
                    }
                    Err(f) => {
                        self.log.push(format!("실패: {}", f.message));
                        self.outcome = Some(Outcome::Failure { message: f.message, journal: f.journal, spec: key.spec });
                    }
                }
                if self.mode == Mode::Disks {
                    self.load_disks();
                }
            }
            Msg::JournalInfo(r) => {
                self.busy = None;
                self.journal_info = Some(r);
            }
            Msg::Recovered(r) => {
                self.busy = None;
                self.preview = None;
                self.journal_info = None;
                match r {
                    Ok(o) if o.nothing_to_do => self.outcome = Some(Outcome::Success("저널의 작업은 이미 완료되어 복구할 것이 없습니다.".into())),
                    Ok(o) => {
                        let msg = format!(
                            "복구 완료: 볼륨이 {}로 되돌아갔습니다 · 검사 {}",
                            human(o.volume_bytes),
                            if o.clean { "통과" } else { "실패 — chkdsk로 확인하세요" }
                        );
                        self.log.push(msg.clone());
                        self.outcome = Some(Outcome::Success(msg));
                    }
                    Err(e) => {
                        self.log.push(format!("복구 실패: {e}"));
                        self.outcome = Some(Outcome::Failure { message: e, journal: None, spec: TargetSpec::Disk { disk: 0, part: 0 } });
                    }
                }
                if self.mode == Mode::Disks {
                    self.load_disks();
                }
            }
            Msg::Panicked(what) => {
                let critical = self.busy.as_ref().is_some_and(|b| b.kind.critical());
                self.busy = None;
                let mut message = format!("내부 오류가 발생했습니다: {what}");
                if critical {
                    message += "\n디스크 작업 중이었다면 사용한 저널로 복구를 실행하세요.";
                }
                self.log.push(message.clone());
                self.outcome = Some(Outcome::Failure { message, journal: None, spec: TargetSpec::Disk { disk: 0, part: 0 } });
            }
        }
    }

    fn selected_part(&self) -> Option<(&DiskEntry, &PartEntry)> {
        let (d, p) = self.selected?;
        let disks = self.disks.as_ref()?.as_ref().ok()?;
        let disk = disks.iter().find(|x| x.number == d)?;
        Some((disk, disk.partitions.iter().find(|x| x.number == p)?))
    }

    // ---- UI ----

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("inhauslab Partition Manager");
            ui.separator();
            let busy = self.busy.is_some();
            ui.add_enabled_ui(!busy, |ui| {
                let before = self.mode;
                ui.radio_value(&mut self.mode, Mode::Disks, "디스크");
                ui.radio_value(&mut self.mode, Mode::Image, "이미지 파일");
                if self.mode != before {
                    self.preview = None;
                    self.outcome = None;
                    if self.mode == Mode::Disks && self.elevated && self.disks.is_none() {
                        self.load_disks();
                    }
                }
                if self.mode == Mode::Disks && self.elevated && ui.button("⟳ 새로 고침").clicked() {
                    self.preview = None;
                    self.load_disks();
                }
            });
        });
        if !self.elevated {
            ui.horizontal(|ui| {
                ui.colored_label(WARN_ORANGE, "⚠ 디스크를 다루려면 관리자 권한이 필요합니다. 지금은 이미지 파일만 다룰 수 있습니다.");
                if ui.button("관리자 권한으로 다시 실행").clicked() {
                    match exfat_win::elevation::relaunch_elevated() {
                        Ok(()) => self.ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                        Err(e) => self.log.push(format!("관리자 권한으로 실행하지 못했습니다: {e}")),
                    }
                }
            });
        }
    }

    fn disks_view(&mut self, ui: &mut egui::Ui) {
        if !self.elevated {
            ui.centered_and_justified(|ui| {
                ui.label("관리자 권한으로 실행하면 디스크 목록이 여기에 표시됩니다.");
            });
            return;
        }
        let disks = match &self.disks {
            None => {
                ui.spinner();
                return;
            }
            Some(Err(e)) => {
                ui.colored_label(ERR_RED, format!("디스크 목록을 읽지 못했습니다: {e}"));
                return;
            }
            Some(Ok(d)) => d.clone(),
        };
        let mut clicked: Option<(u32, u32)> = None;
        let grow_highlight = self.selected_part().is_some_and(|(_, p)| p.growable());
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for d in &disks {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("디스크 {}", d.number)).strong().size(15.0));
                ui.label(
                    RichText::new(format!("{} · {} · 섹터 {} B", human(d.size), d.style, d.sector_size)).weak(),
                );
                let sel = self.selected.filter(|(n, _)| *n == d.number).map(|(_, p)| p);
                if let Some(p) = disk_map(ui, d, sel, grow_highlight && sel.is_some()) {
                    clicked = Some((d.number, p));
                }
                ui.add_space(2.0);
                egui::Grid::new(("parts", d.number)).striped(true).num_columns(6).show(ui, |ui| {
                    for h in ["파티션", "크기", "파일 시스템", "드라이브", "뒤쪽 빈 공간", ""] {
                        ui.label(RichText::new(h).weak());
                    }
                    ui.end_row();
                    for p in &d.partitions {
                        let is_sel = self.selected == Some((d.number, p.number));
                        if ui.selectable_label(is_sel, format!("#{}", p.number)).clicked() {
                            clicked = Some((d.number, p.number));
                        }
                        ui.label(human(p.length));
                        ui.label(p.fs);
                        ui.label(p.mount_points.join(" "));
                        ui.label(if p.free_after > 0 { human(p.free_after) } else { "-".into() });
                        if p.growable() {
                            ui.colored_label(OK_GREEN, "확장 가능");
                        } else if p.fs == "exFAT (interrupted)" {
                            ui.colored_label(ERR_RED, "중단됨 — 복구 필요");
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                    }
                });
                ui.add_space(8.0);
                ui.separator();
            }
        });
        if let Some(c) = clicked
            && self.busy.is_none()
            && self.selected != Some(c)
        {
            self.selected = Some(c);
            self.preview = None;
            self.outcome = None;
            if self.selected_part().is_some_and(|(_, p)| p.growable()) {
                self.request_preview();
            }
        }
    }

    fn image_view(&mut self, ui: &mut egui::Ui) {
        ui.label("디스크 이미지 또는 볼륨 이미지 파일을 확장합니다. 파일 크기를 먼저 늘려 두어야 합니다.");
        ui.add_space(6.0);
        egui::Grid::new("image").num_columns(2).show(ui, |ui| {
            ui.label("이미지 파일");
            if ui.add(egui::TextEdit::singleline(&mut self.image_path).desired_width(f32::INFINITY).hint_text(r"C:\images\volume.img")).changed() {
                self.preview = None;
            }
            ui.end_row();
            ui.label("볼륨 위치(바이트)");
            if ui.text_edit_singleline(&mut self.image_offset).changed() {
                self.preview = None;
            }
            ui.end_row();
        });
    }

    fn details_panel(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy.is_some();
        ui.heading("확장");
        ui.add_space(4.0);

        // Selection summary.
        if self.mode == Mode::Disks {
            match self.selected_part() {
                None => {
                    ui.label("디스크 맵이나 목록에서 exFAT 파티션을 선택하세요.");
                    return;
                }
                Some((d, p)) => {
                    ui.label(RichText::new(format!("디스크 {} · 파티션 {}", d.number, p.number)).strong());
                    ui.label(format!("{} · {} · {}", p.fs, human(p.length), p.mount_points.join(" ")));
                    if p.fs == "exFAT (interrupted)" {
                        ui.colored_label(ERR_RED, "이 볼륨은 확장이 중단된 상태입니다. 아래 '중단된 작업 복구'를 사용하세요.");
                        return;
                    }
                    if p.fs != "exFAT" {
                        ui.colored_label(WARN_ORANGE, "exFAT 파티션이 아닙니다.");
                        return;
                    }
                    if p.logical {
                        ui.colored_label(WARN_ORANGE, "MBR 논리 드라이브는 확장할 수 없습니다.");
                        return;
                    }
                    if p.free_after == 0 {
                        ui.colored_label(WARN_ORANGE, "파티션 바로 뒤에 빈 공간이 없습니다.");
                        return;
                    }
                    ui.label(format!("뒤쪽 빈 공간: {}", human(p.free_after)));
                }
            }
        } else if self.current_spec().is_none() {
            ui.label("이미지 파일 경로를 입력하세요.");
            return;
        }

        ui.separator();
        ui.add_enabled_ui(!busy, |ui| {
            ui.label("새 크기");
            let mut changed = false;
            changed |= ui.radio_value(&mut self.size_max, true, "남은 공간 전부").changed();
            ui.horizontal(|ui| {
                changed |= ui.radio_value(&mut self.size_max, false, "직접 지정").changed();
                let r = ui.add_enabled(!self.size_max, egui::TextEdit::singleline(&mut self.size_text).desired_width(90.0).hint_text("예: 64G"));
                changed |= r.lost_focus() && r.changed();
                if r.changed() {
                    self.preview = None;
                }
            });
            if changed {
                self.preview = None;
            }
            ui.add_space(4.0);
            ui.label("실행 취소 저널");
            ui.add(egui::TextEdit::singleline(&mut self.journal_path).desired_width(f32::INFINITY));
            ui.label(RichText::new("대상과 다른 디스크에 있어야 합니다. 작업이 중단되면 이 파일로 복구합니다.").weak().small());
            ui.add_space(4.0);
            if ui.button("계획 미리보기").clicked() {
                self.request_preview();
            }
        });

        // Preview.
        let key = self.current_key();
        let Some((pkey, result)) = &self.preview else { return };
        if Some(pkey) != key.as_ref() {
            return;
        }
        ui.separator();
        let preview = match result {
            Err(e) => {
                ui.colored_label(ERR_RED, e);
                return;
            }
            Ok(p) => p.clone(),
        };
        if preview.mounted {
            ui.label(RichText::new("마운트된 볼륨에서 읽은 미리보기입니다. 실행할 때 볼륨을 잠근 뒤 다시 계산합니다.").weak().small());
        }
        match &preview.kind {
            PreviewKind::PartitionOnly { fs_bytes, partition_bytes } => {
                ui.colored_label(
                    WARN_ORANGE,
                    format!(
                        "파일 시스템({})이 이미 파티션({})보다 큽니다. 이전 작업에서 파티션 확장만 남았습니다.",
                        human(*fs_bytes),
                        human(*partition_bytes)
                    ),
                );
            }
            PreviewKind::Grow { plan, tx } => {
                let bps = plan.old.bytes_per_sector();
                egui::Grid::new("plan").num_columns(2).striped(true).show(ui, |ui| {
                    ui.label("현재 크기");
                    ui.label(human(plan.old.volume_bytes()));
                    ui.end_row();
                    ui.label("새 크기");
                    ui.label(RichText::new(human(plan.new_volume_length * bps)).strong());
                    ui.end_row();
                    ui.label("늘어나는 용량");
                    ui.colored_label(OK_GREEN, format!("+{}", human(plan.added_bytes())));
                    ui.end_row();
                    ui.label("클러스터");
                    ui.label(format!("{} · {} → {}개", human(plan.old.cluster_size()), plan.old.cluster_count, plan.new_cluster_count));
                    ui.end_row();
                    ui.label("방식");
                    match plan.kind {
                        GrowKind::Simple => ui.label("단순 확장 (FAT 여유 공간 사용)"),
                        GrowKind::RelocateFat { moved_clusters, .. } => ui.label(format!(
                            "FAT 재배치 · 데이터 {} 이동",
                            human(moved_clusters * plan.old.cluster_size())
                        )),
                    };
                    ui.end_row();
                    ui.label("디스크 쓰기");
                    ui.label(format!(
                        "{} (저널 {})",
                        human(tx.total_bytes(Stage::Prepare) + tx.total_bytes(Stage::Commit)),
                        human(tx.total_bytes(Stage::Commit))
                    ));
                    ui.end_row();
                });
                if plan.lost_clusters > 0 {
                    ui.label(format!("참고: 주인 없는 클러스터 {}개가 해제됩니다.", plan.lost_clusters));
                }
            }
        }
        ui.add_space(6.0);
        let can = !busy && !self.journal_path.trim().is_empty();
        if ui.add_enabled(can, egui::Button::new(RichText::new("확장…").strong()).min_size(egui::vec2(120.0, 28.0))).clicked() {
            self.confirm = Some(Confirm {
                key: pkey.clone(),
                expected_bytes: preview.new_volume_bytes(),
                backed_up: false,
                force_dismount: false,
            });
        }
    }

    fn outcome_view(&mut self, ui: &mut egui::Ui) {
        let mut recover: Option<(TargetSpec, PathBuf)> = None;
        let mut dismiss = false;
        match &self.outcome {
            None => return,
            Some(Outcome::Success(m)) => {
                ui.colored_label(OK_GREEN, RichText::new(m).strong());
                dismiss = ui.small_button("닫기").clicked();
            }
            Some(Outcome::Failure { message, journal, spec }) => {
                ui.colored_label(ERR_RED, RichText::new("작업이 실패했습니다").strong());
                egui::ScrollArea::vertical().max_height(160.0).id_salt("failure").show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(message).monospace()).selectable(true));
                });
                ui.horizontal(|ui| {
                    if let Some(j) = journal {
                        if ui.button(RichText::new("지금 복구").strong()).clicked() {
                            recover = Some((spec.clone(), j.clone()));
                        }
                        ui.label(RichText::new("볼륨을 확장 전 상태로 되돌립니다").weak());
                    }
                    if ui.small_button("복사").clicked() {
                        self.ctx.copy_text(message.clone());
                    }
                    dismiss = ui.small_button("닫기").clicked();
                });
            }
        }
        if let Some((spec, j)) = recover {
            self.start_recover(spec, j);
        } else if dismiss {
            self.outcome = None;
        }
    }

    fn recover_section(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("중단된 작업 복구").default_open(false).show(ui, |ui| {
            ui.label(RichText::new("확장이 중단되었다면 그때 사용한 저널 파일로 볼륨을 되돌립니다.").weak().small());
            ui.add_enabled_ui(self.busy.is_none(), |ui| {
                ui.horizontal(|ui| {
                    if ui.add(egui::TextEdit::singleline(&mut self.recover_path).desired_width(220.0).hint_text("저널 파일 경로")).changed() {
                        self.journal_info = None;
                    }
                    if ui.button("저널 확인").clicked() && !self.recover_path.trim().is_empty() {
                        self.inspect_journal();
                    }
                });
                let mut start: Option<(TargetSpec, PathBuf)> = None;
                match &self.journal_info {
                    None => {}
                    Some(Err(e)) => {
                        ui.colored_label(ERR_RED, e);
                    }
                    Some(Ok(s)) => {
                        ui.label(&s.description);
                        ui.label(format!("저장된 원본 {}개 · {}", s.records, human(s.saved_bytes)));
                        if s.complete {
                            ui.colored_label(OK_GREEN, "이 작업은 정상적으로 끝났습니다. 복구할 것이 없습니다.");
                        } else if let Some(t) = &s.target {
                            ui.colored_label(WARN_ORANGE, format!("중단된 작업입니다. 대상: {}", t.cli_args()));
                            if ui.button(RichText::new("복구 실행").strong()).clicked() {
                                start = Some((t.clone(), PathBuf::from(self.recover_path.trim().trim_matches('"'))));
                            }
                        } else {
                            ui.colored_label(ERR_RED, "저널에서 대상을 알 수 없습니다. CLI의 recover 명령을 사용하세요.");
                        }
                    }
                }
                if let Some((t, j)) = start {
                    self.start_recover(t, j);
                }
            });
        });
    }

    fn confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(c) = &mut self.confirm else { return };
        let Some((_, Ok(preview))) = &self.preview else {
            self.confirm = None;
            return;
        };
        let mut go = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("confirm")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading("확장을 시작할까요?");
            ui.add_space(6.0);
            ui.label(format!("대상: {}", preview.label));
            ui.label(format!("새 크기: {}", human(preview.new_volume_bytes())));
            ui.label(format!("저널: {}", self.journal_path.trim()));
            ui.add_space(6.0);
            ui.label("작업 중에는 볼륨이 마운트 해제되어 접근할 수 없습니다. 작업 중 전원이 꺼지면 저널로 복구해야 합니다.");
            ui.add_space(6.0);
            ui.checkbox(&mut c.backed_up, "중요한 데이터를 백업했습니다");
            ui.checkbox(&mut c.force_dismount, "열린 파일이 있어도 강제로 마운트 해제");
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(c.backed_up, egui::Button::new(RichText::new("확장 시작").strong())).clicked() {
                    go = true;
                }
                if ui.button("취소").clicked() {
                    cancel = true;
                }
            });
        });
        if go {
            let c = self.confirm.take().unwrap();
            self.start_extend(c);
        } else if cancel || modal.should_close() {
            self.confirm = None;
        }
    }

    fn busy_modal(&mut self, ctx: &egui::Context) {
        let Some(b) = &self.busy else { return };
        if !b.kind.critical() {
            return;
        }
        egui::Modal::new(egui::Id::new("busy")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading(&b.title);
            ui.add_space(6.0);
            match &b.progress {
                Some((done, total, stage, what)) => {
                    let frac = if *total > 0 { *done as f32 / *total as f32 } else { 0.0 };
                    ui.add(egui::ProgressBar::new(frac).show_percentage().animate(true));
                    let stage_label = match stage {
                        Stage::Prepare => "준비",
                        Stage::Commit => "기록",
                    };
                    ui.label(format!("{stage_label}: {what}"));
                    ui.label(RichText::new(format!("{} / {}", human(*done), human(*total))).weak());
                }
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(self.log.last().cloned().unwrap_or_default());
                    });
                }
            }
            ui.add_space(6.0);
            ui.colored_label(WARN_ORANGE, "작업이 끝날 때까지 창을 닫거나 컴퓨터를 끄지 마세요.");
            if self.close_warning {
                ui.colored_label(ERR_RED, "디스크에 쓰는 중이라 지금은 닫을 수 없습니다.");
            }
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(m) = self.rx.try_recv() {
            self.handle(m);
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.busy.as_ref().is_some_and(|b| b.kind.critical()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_warning = true;
        }

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            ui.add_space(4.0);
        });
        egui::TopBottomPanel::bottom("log").resizable(true).default_height(90.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("기록").weak());
                if let Some(b) = &self.busy
                    && !b.kind.critical()
                {
                    ui.spinner();
                    ui.label(RichText::new(&b.title).weak());
                }
            });
            egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                for l in &self.log {
                    ui.label(RichText::new(l).monospace().small());
                }
            });
        });
        egui::SidePanel::right("details").resizable(true).default_width(380.0).min_width(320.0).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(4.0);
                self.outcome_view(ui);
                if self.outcome.is_some() {
                    ui.separator();
                }
                self.details_panel(ui);
                ui.add_space(10.0);
                ui.separator();
                self.recover_section(ui);
            });
        });
        egui::CentralPanel::default().show(ctx, |ui| match self.mode {
            Mode::Disks => self.disks_view(ui),
            Mode::Image => self.image_view(ui),
        });

        self.confirm_modal(ctx);
        self.busy_modal(ctx);
    }
}
