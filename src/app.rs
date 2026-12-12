//! Slint controller. Disk work runs on a worker thread and reports progress
//! with [`slint::invoke_from_event_loop`].

slint::include_modules!();

use crate::core::convert::{
    execute_conversion, plan_conversion, ConvertOp, ConvertRequest, PlannedOp,
};
use crate::core::create::{create_blank_image, CreateRequest};
use crate::core::detect::inspect_file;
use crate::core::error::Error;
use crate::core::names::normalize_stem;
use crate::core::progress::Progress;
use crate::core::size::{format_bytes, format_bytes_short};
use crate::core::validate::{validate_create, CreateForm, ImageKind};
use crate::platform::{
    clear_contiguous_space, elevation, extent_report, make_contiguous, relaunch_elevated,
    volume_facts, ClearStatus, Elevation,
};
use slint::{ComponentHandle, ModelRc, VecModel, Weak};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
    None,
    Create,
    Convert,
}

struct Session {
    plans: RefCell<Vec<PlannedOp>>,
    output: Arc<Mutex<Option<PathBuf>>>,
    cancel: RefCell<Arc<AtomicBool>>,
    pending: RefCell<Pending>,
    skip_clear: Cell<bool>,
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()?;

    let ui = AppWindow::new()?;
    ui.set_version_label(format!("Version {}", crate::version()).into());
    let session = Rc::new(Session {
        plans: RefCell::new(Vec::new()),
        output: Arc::new(Mutex::new(None)),
        cancel: RefCell::new(Arc::new(AtomicBool::new(false))),
        pending: RefCell::new(Pending::None),
        skip_clear: Cell::new(false),
    });
    wire(&ui, &session);
    refresh_create(&ui);
    ui.run()?;
    Ok(())
}

fn wire(ui: &AppWindow, session: &Rc<Session>) {
    let weak = ui.as_weak();

    {
        let weak = weak.clone();
        ui.on_kind_selected(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            dismiss_clear_warning(&ui);
            ui.set_image_kind(index);
            if index == 2 {
                ui.set_size_locked(true);
                ui.set_size_text("1.44 MB".into());
            } else if ui.get_size_locked() {
                ui.set_size_locked(false);
                if ui.get_size_text().as_str() == "1.44 MB" {
                    ui.set_size_text("8 GiB".into());
                }
            }
            refresh_create(&ui);
        });
    }
    {
        let weak = weak.clone();
        ui.on_size_edited(move |_| {
            if let Some(ui) = weak.upgrade() {
                dismiss_clear_warning(&ui);
                refresh_create(&ui);
            }
        });
    }
    {
        let weak = weak.clone();
        ui.on_name_edited(move |_| {
            if let Some(ui) = weak.upgrade() {
                dismiss_clear_warning(&ui);
                refresh_create(&ui);
            }
        });
    }
    {
        let weak = weak.clone();
        ui.on_browse_folder(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = rfd::FileDialog::new()
                .set_title("Save folder")
                .pick_folder()
            {
                dismiss_clear_warning(&ui);
                ui.set_folder(path.to_string_lossy().to_string().into());
                refresh_create(&ui);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_create_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            session.skip_clear.set(false);
            begin_create(&ui, &session, false);
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_clear_space_toggled(move || {
            if let Some(ui) = weak.upgrade() {
                dismiss_clear_warning(&ui);
            }
            session.skip_clear.set(false);
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_create_anyway_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            session.skip_clear.set(true);
            dismiss_clear_warning(&ui);
            begin_create(&ui, &session, false);
        });
    }
    {
        let weak = weak.clone();
        ui.on_dismiss_clear_warning(move || {
            if let Some(ui) = weak.upgrade() {
                dismiss_clear_warning(&ui);
            }
        });
    }
    {
        let session = session.clone();
        ui.on_cancel_clicked(move || {
            session.cancel.borrow().store(true, Ordering::Relaxed);
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_defrag_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(path) = session
                .output
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clone()
            else {
                return;
            };
            start_defrag(&ui, &session, path);
        });
    }
    {
        let weak = weak.clone();
        ui.on_elevate_clicked(move || {
            if relaunch_elevated().is_ok() {
                if let Some(ui) = weak.upgrade() {
                    let _ = ui.hide();
                }
                let _ = slint::quit_event_loop();
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_confirm_overwrite(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_show_overwrite(false);
            let pending = *session.pending.borrow();
            *session.pending.borrow_mut() = Pending::None;
            match pending {
                Pending::Create => begin_create(&ui, &session, true),
                Pending::Convert => begin_convert(&ui, &session, true),
                Pending::None => {}
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_dismiss_overwrite(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_show_overwrite(false);
            }
            *session.pending.borrow_mut() = Pending::None;
            session.skip_clear.set(false);
        });
    }
    {
        let weak = weak.clone();
        ui.on_dismiss_about(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_show_about(false);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_browse_source(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dialog = rfd::FileDialog::new()
                .set_title("Open disk image")
                .add_filter(
                    "Disk images",
                    &[
                        "vhd", "rmd", "vhdx", "vmdk", "img", "ima", "dsk", "bin", "vfd", "bif",
                        "flp",
                    ],
                )
                .add_filter("All files", &["*"]);
            if let Some(path) = dialog.pick_file() {
                ui.set_source_path(path.to_string_lossy().to_string().into());
                refresh_convert(&ui, &session);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_source_edited(move |_| {
            if let Some(ui) = weak.upgrade() {
                refresh_convert(&ui, &session);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_choose_option(move |index| {
            if let Some(ui) = weak.upgrade() {
                ui.set_selected_option(index);
                apply_selection(&ui, &session);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_output_stem_edited(move |_| {
            if let Some(ui) = weak.upgrade() {
                apply_selection(&ui, &session);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_browse_output(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(path) = rfd::FileDialog::new()
                .set_title("Output folder")
                .pick_folder()
            {
                ui.set_output_folder(path.to_string_lossy().to_string().into());
                apply_selection(&ui, &session);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_convert_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            begin_convert(&ui, &session, false);
        });
    }
}

fn refresh_create(ui: &AppWindow) {
    let folder = ui.get_folder().to_string();
    let form = CreateForm {
        kind: ImageKind::from_index(ui.get_image_kind()),
        size_text: ui.get_size_text().to_string(),
        directory: folder.clone(),
        stem: ui.get_file_stem().to_string(),
    };
    let volume = if folder.is_empty() {
        None
    } else {
        let directory = PathBuf::from(&folder);
        let stem = normalize_stem(&form.stem);
        let destination = directory.join(format!("{stem}.{}", form.kind.extension()));
        volume_facts(&directory, &destination).ok()
    };
    if let Some(facts) = &volume {
        if facts.exists {
            ui.set_volume_label(
                format!(
                    "{} · {} free",
                    display_fs(&facts.filesystem),
                    format_bytes_short(facts.free_bytes)
                )
                .into(),
            );
        } else {
            ui.set_volume_label("Choose a save folder that exists.".into());
        }
    } else {
        ui.set_volume_label("Choose a save folder.".into());
    }
    let validation = validate_create(&form, volume.as_ref());
    ui.set_byte_label(validation.byte_label.into());
    ui.set_extension_suffix(format!(".{}", validation.extension).into());
    ui.set_validation_message(validation.message.into());
    ui.set_create_enabled(validation.ok);
}

fn display_fs(name: &str) -> &str {
    if name.is_empty() {
        "Volume"
    } else {
        name
    }
}

fn begin_create(ui: &AppWindow, session: &Rc<Session>, overwrite: bool) {
    if ui.get_busy() {
        return;
    }
    refresh_create(ui);
    if !ui.get_create_enabled() && !overwrite {
        return;
    }
    let form = CreateForm {
        kind: ImageKind::from_index(ui.get_image_kind()),
        size_text: ui.get_size_text().to_string(),
        directory: ui.get_folder().to_string(),
        stem: ui.get_file_stem().to_string(),
    };
    let directory = PathBuf::from(&form.directory);
    let validation = validate_create(
        &form,
        volume_facts(
            &directory,
            &directory.join(format!(
                "{}.{}",
                normalize_stem(&form.stem),
                form.kind.extension()
            )),
        )
        .ok()
        .as_ref(),
    );
    if !validation.ok {
        ui.set_validation_message(validation.message.into());
        ui.set_create_enabled(false);
        return;
    }
    let destination = directory.join(format!("{}.{}", validation.stem, validation.extension));
    if destination.exists() && !overwrite {
        *session.pending.borrow_mut() = Pending::Create;
        ui.set_overwrite_message(
            format!("{} already exists. Replace it?", destination.display()).into(),
        );
        ui.set_show_overwrite(true);
        return;
    }
    let skip_clear = session.skip_clear.get();
    session.skip_clear.set(false);
    let clear_first = ui.get_clear_space() && !skip_clear;
    let needed_bytes = validation.file_bytes;
    let request = CreateRequest {
        kind: form.kind,
        virtual_bytes: validation.virtual_bytes,
        directory,
        stem: validation.stem,
        overwrite: true,
    };
    let weak = ui.as_weak();
    let cancel = Arc::new(AtomicBool::new(false));
    *session.cancel.borrow_mut() = cancel.clone();
    let output = session.output.clone();
    mark_busy(ui);
    spawn(weak, cancel, move |cancel, progress| {
        if clear_first {
            match clear_contiguous_space(&request.directory, needed_bytes, cancel, progress)? {
                ClearStatus::Ready { .. } => {}
                ClearStatus::UnableToClear { reason, .. } => {
                    return Ok(Finished::clear_blocked(clear_warning_text(&reason), false));
                }
                ClearStatus::NeedsElevation { reason } => {
                    return Ok(Finished::clear_blocked(clear_warning_text(&reason), true));
                }
            }
        }
        let outcome = create_blank_image(&request, cancel, progress)?;
        let message = outcome_message(
            &outcome.path,
            outcome.fragments.as_ref().map(|report| report.summary()),
            outcome.fragment_error.as_deref(),
        );
        let show_defrag = outcome
            .fragments
            .as_ref()
            .is_some_and(|report| !report.contiguous || report.sparse);
        *output.lock().unwrap_or_else(|err| err.into_inner()) = Some(outcome.path);
        Ok(Finished::done(message, show_defrag, false))
    });
}

fn dismiss_clear_warning(ui: &AppWindow) {
    ui.set_clear_warning("".into());
    ui.set_show_clear_elevate(false);
}

fn clear_warning_text(reason: &str) -> String {
    let reason = reason.trim();
    if reason
        .to_ascii_lowercase()
        .contains("create the image anyway")
    {
        reason.to_string()
    } else {
        format!("{reason} Create the image anyway?")
    }
}

fn refresh_convert(ui: &AppWindow, session: &Rc<Session>) {
    let path = PathBuf::from(ui.get_source_path().to_string());
    ui.set_result_text("".into());
    ui.set_show_defrag(false);
    ui.set_show_elevate(false);
    if ui.get_source_path().is_empty() {
        clear_convert(ui, session);
        return;
    }
    let inspection = match inspect_file(&path) {
        Ok(inspection) => inspection,
        Err(err) => {
            clear_convert(ui, session);
            ui.set_blocked_reason(err.to_string().into());
            return;
        }
    };
    let fragments = extent_report(&path).ok();
    let plan = plan_conversion(&inspection, fragments.as_ref().map(|report| report.extents));
    ui.set_summary_visible(true);
    ui.set_summary_format(inspection.format.label().into());
    ui.set_summary_size(
        format!(
            "{} bytes ({})",
            format_bytes(inspection.virtual_size),
            format_bytes_short(inspection.virtual_size)
        )
        .into(),
    );
    ui.set_summary_payload(inspection.payload.label().into());
    ui.set_summary_role(inspection.role.label().into());
    ui.set_summary_fragments(
        fragments
            .as_ref()
            .map(|report| report.summary())
            .unwrap_or_else(|| "Fragment check unavailable".to_string())
            .into(),
    );
    ui.set_blocked_reason(plan.blocked_reason.unwrap_or_default().into());
    let model: Vec<ConvertOption> = plan
        .options
        .iter()
        .map(|item| ConvertOption {
            title: item.title.clone().into(),
            detail: item.detail.clone().into(),
        })
        .collect();
    ui.set_options(ModelRc::new(VecModel::from(model)));
    *session.plans.borrow_mut() = plan.options;
    if session.plans.borrow().is_empty() {
        ui.set_selected_option(-1);
        ui.set_output_visible(false);
        ui.set_convert_enabled(false);
        return;
    }
    ui.set_selected_option(0);
    if ui.get_output_stem().is_empty() || ui.get_output_folder().is_empty() {
        ui.set_output_stem(
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default()
                .into(),
        );
        ui.set_output_folder(
            path.parent()
                .unwrap_or_else(|| Path::new("."))
                .to_string_lossy()
                .to_string()
                .into(),
        );
    }
    apply_selection(ui, session);
}

fn clear_convert(ui: &AppWindow, session: &Rc<Session>) {
    ui.set_summary_visible(false);
    ui.set_blocked_reason("".into());
    ui.set_options(ModelRc::new(VecModel::from(Vec::new())));
    ui.set_selected_option(-1);
    ui.set_output_visible(false);
    ui.set_convert_enabled(false);
    session.plans.borrow_mut().clear();
}

fn apply_selection(ui: &AppWindow, session: &Rc<Session>) {
    let index = ui.get_selected_option();
    let plans = session.plans.borrow();
    let Some(plan) = plans.get(index as usize) else {
        ui.set_output_visible(false);
        ui.set_convert_enabled(false);
        return;
    };
    let current = Path::new(ui.get_source_path().as_str())
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let extension = plan.op.extension(&current);
    ui.set_output_extension(format!(".{extension}").into());
    ui.set_output_visible(true);
    let stem_ok = normalize_stem(ui.get_output_stem().as_str());
    let folder_ok = !ui.get_output_folder().is_empty();
    ui.set_convert_enabled(!stem_ok.is_empty() && folder_ok && !ui.get_busy());
}

fn begin_convert(ui: &AppWindow, session: &Rc<Session>, overwrite: bool) {
    if ui.get_busy() || !ui.get_convert_enabled() && !overwrite {
        return;
    }
    let index = ui.get_selected_option() as usize;
    let Some(plan) = session.plans.borrow().get(index).cloned() else {
        return;
    };
    let source = PathBuf::from(ui.get_source_path().to_string());
    let output_dir = PathBuf::from(ui.get_output_folder().to_string());
    let stem = normalize_stem(ui.get_output_stem().as_str());
    let current_ext = crate::core::names::extension_of(&source);
    let extension = plan.op.extension(&current_ext).to_string();
    let destination = output_dir.join(format!("{stem}.{extension}"));
    if plan.op.copies_data() && destination == source {
        ui.set_blocked_reason(
            "Choose a different file name. Structural conversion does not overwrite the original."
                .into(),
        );
        return;
    }
    if destination != source && destination.exists() && !overwrite {
        *session.pending.borrow_mut() = Pending::Convert;
        ui.set_overwrite_message(
            format!("{} already exists. Replace it?", destination.display()).into(),
        );
        ui.set_show_overwrite(true);
        return;
    }
    let request = ConvertRequest {
        source,
        op: plan.op,
        output_dir,
        output_stem: stem,
        overwrite: true,
    };
    let weak = ui.as_weak();
    let cancel = Arc::new(AtomicBool::new(false));
    *session.cancel.borrow_mut() = cancel.clone();
    let output = session.output.clone();
    mark_busy(ui);
    spawn(weak, cancel, move |cancel, progress| {
        let outcome = execute_conversion(&request, cancel, progress)?;
        let show_defrag = outcome
            .fragments
            .as_ref()
            .is_some_and(|report| !report.contiguous || report.sparse)
            && !matches!(request.op, ConvertOp::RewriteContiguous);
        let message = outcome_message(
            &outcome.path,
            outcome.fragments.as_ref().map(|report| report.summary()),
            outcome.fragment_error.as_deref(),
        );
        *output.lock().unwrap_or_else(|err| err.into_inner()) = Some(outcome.path);
        Ok(Finished::done(message, show_defrag, false))
    });
}

fn start_defrag(ui: &AppWindow, session: &Rc<Session>, path: PathBuf) {
    if ui.get_busy() {
        return;
    }
    let weak = ui.as_weak();
    let cancel = Arc::new(AtomicBool::new(false));
    *session.cancel.borrow_mut() = cancel.clone();
    let output = session.output.clone();
    mark_busy(ui);
    spawn(
        weak,
        cancel,
        move |cancel, progress| match make_contiguous(&path, cancel, progress) {
            Ok(outcome) => {
                let message = format!(
                    "{}\n{}\n{}",
                    path.display(),
                    outcome.method,
                    outcome.fragments.summary()
                );
                *output.lock().unwrap_or_else(|err| err.into_inner()) = Some(path);
                Ok(Finished::done(
                    message,
                    !outcome.fragments.contiguous,
                    false,
                ))
            }
            Err(err) => Err(err),
        },
    );
}

struct Finished {
    message: String,
    show_defrag: bool,
    show_elevate: bool,
    clear_warning: String,
    show_clear_elevate: bool,
}

impl Finished {
    fn done(message: String, show_defrag: bool, show_elevate: bool) -> Self {
        Self {
            message,
            show_defrag,
            show_elevate,
            clear_warning: String::new(),
            show_clear_elevate: false,
        }
    }

    fn clear_blocked(warning: String, elevate: bool) -> Self {
        Self {
            message: String::new(),
            show_defrag: false,
            show_elevate: false,
            clear_warning: warning,
            show_clear_elevate: elevate,
        }
    }
}

fn spawn<Work>(weak: Weak<AppWindow>, cancel: Arc<AtomicBool>, work: Work)
where
    Work: FnOnce(&AtomicBool, &mut dyn FnMut(Progress)) -> Result<Finished, Error> + Send + 'static,
{
    std::thread::Builder::new()
        .name("iodd-worker".to_string())
        .spawn(move || {
            let mut last_pct = -1i32;
            let weak_progress = weak.clone();
            let result = work(&cancel, &mut |progress| {
                let pct = (progress.fraction() * 100.0) as i32;
                if pct == last_pct && progress.bytes_done != progress.bytes_total {
                    return;
                }
                last_pct = pct;
                let label = format!(
                    "{} · {} / {} bytes · {pct}%",
                    progress.phase,
                    format_bytes(progress.bytes_done),
                    format_bytes(progress.bytes_total)
                );
                let fraction = progress.fraction();
                let weak_progress = weak_progress.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_progress.upgrade() {
                        ui.set_progress_value(fraction);
                        ui.set_progress_label(label.into());
                    }
                });
            });
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                ui.set_busy(false);
                match result {
                    Ok(finished) => {
                        ui.set_result_text(finished.message.into());
                        ui.set_show_defrag(finished.show_defrag);
                        ui.set_show_elevate(finished.show_elevate);
                        ui.set_clear_warning(finished.clear_warning.into());
                        ui.set_show_clear_elevate(finished.show_clear_elevate);
                        refresh_create(&ui);
                    }
                    Err(err) => {
                        ui.set_result_text(err.to_string().into());
                        ui.set_show_defrag(false);
                        ui.set_show_elevate(
                            err.is_elevation()
                                || (elevation() == Elevation::NotElevated
                                    && err.to_string().contains("Administrator")),
                        );
                        refresh_create(&ui);
                    }
                }
            });
        })
        .ok();
}

fn mark_busy(ui: &AppWindow) {
    ui.set_busy(true);
    ui.set_progress_value(0.0);
    ui.set_progress_label("Starting".into());
    ui.set_result_text("".into());
    ui.set_show_defrag(false);
    ui.set_show_elevate(false);
    dismiss_clear_warning(ui);
    ui.set_create_enabled(false);
    ui.set_convert_enabled(false);
}

fn outcome_message(path: &Path, fragments: Option<String>, error: Option<&str>) -> String {
    match (fragments, error) {
        (Some(summary), _) => format!("{}\n{summary}", path.display()),
        (None, Some(error)) => format!("{}\nFragment check unavailable: {error}", path.display()),
        (None, None) => path.display().to_string(),
    }
}
