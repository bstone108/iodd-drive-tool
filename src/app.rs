//! Slint controller. Disk work runs on a worker thread and reports progress
//! with [`slint::invoke_from_event_loop`].

slint::include_modules!();

use crate::core::convert::{
    converted_output_bytes, execute_conversion, plan_conversion, ConvertOp, ConvertRequest,
    PlannedOp,
};
use crate::core::convert_form::ConvertFormState;
use crate::core::create::{
    create_blank_image, create_blank_image_fast, fast_create_choice, is_ntfs, CreateRequest,
};
use crate::core::detect::inspect_file;
use crate::core::error::Error;
use crate::core::names::normalize_stem;
use crate::core::progress::Progress;
use crate::core::size::{format_bytes, format_bytes_short};
use crate::core::updater::{
    compare_versions, fetch_latest, should_auto_update, VersionRelation, LATEST_RELEASE_PAGE,
};
use crate::core::validate::{validate_create, CreateForm, ImageKind};
use crate::platform::{
    clear_contiguous_space, clear_for_conversion, consolidate_new_image, elevation, extent_report,
    make_contiguous, open_url, pick_folder, relaunch_elevated, relaunch_elevated_with_args,
    stage_release, volume_facts, ClearStatus, Elevation, FolderPick, StageOutcome, StagedUpdate,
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
    fast_ntfs: Cell<bool>,
    convert_form: RefCell<ConvertFormState>,
    update: Arc<Mutex<UpdateSlot>>,
}

struct UpdateSlot {
    inflight: bool,
    staged: Option<StagedUpdate>,
    release_url: String,
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let auto = crate::cli::parse_auto_create(&args)?;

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
        fast_ntfs: Cell::new(false),
        convert_form: RefCell::new(ConvertFormState::new()),
        update: Arc::new(Mutex::new(UpdateSlot {
            inflight: false,
            staged: None,
            release_url: String::new(),
        })),
    });
    wire(&ui, &session);
    let launch_create = auto.is_some();
    if let Some(auto) = auto {
        apply_auto_create(&ui, &auto);
    } else {
        refresh_create(&ui);
    }

    let update_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let session = session.clone();
        update_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(700),
            move || {
                if let Some(ui) = weak.upgrade() {
                    begin_update_check(&ui, &session, false);
                }
            },
        );
    }
    let auto_timer = slint::Timer::default();
    if launch_create {
        let weak = ui.as_weak();
        let session = session.clone();
        auto_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(80),
            move || {
                let Some(ui) = weak.upgrade() else { return };
                session.fast_ntfs.set(use_fast_ntfs(&ui));
                begin_create(&ui, &session, false);
            },
        );
    }
    ui.run()?;
    drop(update_timer);
    drop(auto_timer);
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
            match pick_folder("Save folder", None) {
                FolderPick::Selected(path) => {
                    dismiss_clear_warning(&ui);
                    ui.set_folder(path.to_string_lossy().to_string().into());
                    refresh_create(&ui);
                }
                FolderPick::Cancelled => {}
                FolderPick::Unavailable(message) => {
                    ui.set_validation_message(message.into());
                }
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_create_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            session.skip_clear.set(false);
            if request_fast_elevation(&ui) {
                return;
            }
            session.fast_ntfs.set(use_fast_ntfs(&ui));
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
        ui.on_fast_create_toggled(move || {
            if let Some(ui) = weak.upgrade() {
                dismiss_clear_warning(&ui);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_check_updates(move || {
            if let Some(ui) = weak.upgrade() {
                begin_update_check(&ui, &session, true);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_relaunch_update(move || {
            let Some(ui) = weak.upgrade() else { return };
            let staged = session
                .update
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .staged
                .clone();
            let Some(staged) = staged else { return };
            match staged.relaunch() {
                Ok(()) => {
                    let _ = ui.hide();
                    let _ = slint::quit_event_loop();
                }
                Err(err) => ui.set_update_status(err.to_string().into()),
            }
        });
    }
    {
        let weak = weak.clone();
        ui.on_dismiss_update(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_update_banner(false);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_open_update_page(move || {
            let url = session
                .update
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .release_url
                .clone();
            let url = if url.is_empty() {
                LATEST_RELEASE_PAGE.to_string()
            } else {
                url
            };
            if let Err(err) = open_url(&url) {
                if let Some(ui) = weak.upgrade() {
                    ui.set_update_status(err.to_string().into());
                }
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
                        "vhd", "rmd", "vhdx", "vmdk", "vdi", "qcow2", "qcow", "iso", "img", "ima",
                        "dsk", "bin", "vfd", "bif", "flp",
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
        ui.on_output_folder_edited(move |value| {
            if let Some(ui) = weak.upgrade() {
                session.convert_form.borrow_mut().set_folder_overridden();
                ui.set_output_folder(value);
                apply_selection(&ui, &session);
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_browse_output(move || {
            let Some(ui) = weak.upgrade() else { return };
            let current = PathBuf::from(ui.get_output_folder().to_string());
            let start = if current.is_dir() {
                Some(current.clone())
            } else {
                current.parent().map(Path::to_path_buf)
            };
            match pick_folder("Output folder", start.as_deref()) {
                FolderPick::Selected(path) => {
                    let text = path.to_string_lossy().to_string();
                    session.convert_form.borrow_mut().set_folder_overridden();
                    ui.set_output_folder(text.into());
                    apply_selection(&ui, &session);
                }
                FolderPick::Cancelled => {}
                FolderPick::Unavailable(message) => {
                    ui.set_result_text(message.into());
                }
            }
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_convert_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            session.skip_clear.set(false);
            begin_convert(&ui, &session, false);
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_convert_clear_space_toggled(move || {
            if let Some(ui) = weak.upgrade() {
                dismiss_convert_clear_warning(&ui);
            }
            session.skip_clear.set(false);
        });
    }
    {
        let weak = weak.clone();
        let session = session.clone();
        ui.on_convert_anyway_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            session.skip_clear.set(true);
            dismiss_convert_clear_warning(&ui);
            begin_convert(&ui, &session, false);
        });
    }
    {
        let weak = weak.clone();
        ui.on_dismiss_convert_clear_warning(move || {
            if let Some(ui) = weak.upgrade() {
                dismiss_convert_clear_warning(&ui);
            }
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
    apply_fast_checkbox(ui);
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
    let fast = session.fast_ntfs.get();
    mark_busy(ui);
    spawn(weak, cancel, move |cancel, progress| {
        if clear_first {
            match clear_contiguous_space(&request.directory, needed_bytes, cancel, progress)? {
                ClearStatus::Ready { .. } => {}
                ClearStatus::UnableToClear { reason, .. } => {
                    return Ok(Finished::clear_blocked(
                        clear_warning_text(&reason, "Create the image anyway?"),
                        false,
                        false,
                    ));
                }
                ClearStatus::NeedsElevation { reason } => {
                    return Ok(Finished::clear_blocked(
                        clear_warning_text(&reason, "Create the image anyway?"),
                        true,
                        false,
                    ));
                }
            }
        }
        let outcome = if fast {
            create_blank_image_fast(&request, cancel, progress)?
        } else {
            create_blank_image(&request, cancel, progress)?
        };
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

fn dismiss_convert_clear_warning(ui: &AppWindow) {
    ui.set_convert_clear_warning("".into());
    ui.set_convert_show_clear_elevate(false);
}

fn clear_warning_text(reason: &str, question: &str) -> String {
    let reason = reason.trim();
    let lower = reason.to_ascii_lowercase();
    if lower.contains("create the image anyway") || lower.contains("convert anyway") {
        reason.to_string()
    } else {
        format!("{reason} {question}")
    }
}

fn refresh_convert(ui: &AppWindow, session: &Rc<Session>) {
    dismiss_convert_clear_warning(ui);
    let source_text = ui.get_source_path().to_string();
    let path = PathBuf::from(&source_text);
    ui.set_result_text("".into());
    ui.set_show_defrag(false);
    ui.set_show_elevate(false);
    if let Some(update) = session
        .convert_form
        .borrow_mut()
        .source_changed(&source_text)
    {
        if let Some(folder) = update.folder {
            ui.set_output_folder(folder.into());
        }
        ui.set_output_stem(update.stem.into());
    }
    if source_text.is_empty() {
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
    dismiss_convert_clear_warning(ui);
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
    if plan.op.copies_data()
        && destination == source
        && !matches!(plan.op, ConvertOp::RewriteContiguous)
    {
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
    let skip_clear = session.skip_clear.get();
    session.skip_clear.set(false);
    let writes_new = plan.op.writes_new_file(&source, &destination);
    let clear_first = ui.get_convert_clear_space() && !skip_clear && writes_new;
    let source_for_pin = if writes_new && destination != source {
        Some(source.clone())
    } else {
        None
    };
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
        if clear_first {
            let inspection = inspect_file(&request.source)?;
            let needed = converted_output_bytes(&inspection, &request.op)?;
            match clear_for_conversion(
                &request.output_dir,
                needed,
                &request.source,
                cancel,
                progress,
            )? {
                ClearStatus::Ready { .. } => {}
                ClearStatus::UnableToClear { reason, .. } => {
                    return Ok(Finished::clear_blocked(
                        clear_warning_text(&reason, "Convert anyway?"),
                        false,
                        true,
                    ));
                }
                ClearStatus::NeedsElevation { reason } => {
                    return Ok(Finished::clear_blocked(
                        clear_warning_text(&reason, "Convert anyway?"),
                        true,
                        true,
                    ));
                }
            }
        }
        let outcome = execute_conversion(&request, cancel, progress)?;
        if writes_new {
            consolidate_new_image(&outcome.path, source_for_pin.as_deref());
        }
        let (fragments, fragment_error) = match extent_report(&outcome.path) {
            Ok(report) => (Some(report), None),
            Err(err) => (outcome.fragments.clone(), Some(err.to_string())),
        };
        let show_defrag = fragments
            .as_ref()
            .is_some_and(|report| !report.contiguous || report.sparse)
            && !matches!(request.op, ConvertOp::RewriteContiguous);
        let message = outcome_message(
            &outcome.path,
            fragments.as_ref().map(|report| report.summary()),
            fragment_error.as_deref(),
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
    clear_for_convert: bool,
}

impl Finished {
    fn done(message: String, show_defrag: bool, show_elevate: bool) -> Self {
        Self {
            message,
            show_defrag,
            show_elevate,
            clear_warning: String::new(),
            show_clear_elevate: false,
            clear_for_convert: false,
        }
    }

    fn clear_blocked(warning: String, elevate: bool, convert: bool) -> Self {
        Self {
            message: String::new(),
            show_defrag: false,
            show_elevate: false,
            clear_warning: warning,
            show_clear_elevate: elevate,
            clear_for_convert: convert,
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
                        if finished.clear_for_convert {
                            ui.set_convert_clear_warning(finished.clear_warning.into());
                            ui.set_convert_show_clear_elevate(finished.show_clear_elevate);
                            ui.set_clear_warning("".into());
                            ui.set_show_clear_elevate(false);
                        } else {
                            ui.set_clear_warning(finished.clear_warning.into());
                            ui.set_show_clear_elevate(finished.show_clear_elevate);
                            ui.set_convert_clear_warning("".into());
                            ui.set_convert_show_clear_elevate(false);
                        }
                        refresh_after_work(&ui);
                    }
                    Err(err) => {
                        ui.set_result_text(err.to_string().into());
                        ui.set_show_defrag(false);
                        ui.set_show_elevate(
                            err.is_elevation()
                                || (elevation() == Elevation::NotElevated
                                    && err.to_string().contains("Administrator")),
                        );
                        refresh_after_work(&ui);
                    }
                }
            });
        })
        .ok();
}

fn refresh_after_work(ui: &AppWindow) {
    refresh_create(ui);
    let stem_ok = !normalize_stem(ui.get_output_stem().as_str()).is_empty();
    let folder_ok = !ui.get_output_folder().is_empty();
    ui.set_convert_enabled(
        stem_ok
            && folder_ok
            && ui.get_selected_option() >= 0
            && ui.get_output_visible()
            && !ui.get_busy(),
    );
}

fn mark_busy(ui: &AppWindow) {
    ui.set_busy(true);
    ui.set_progress_value(0.0);
    ui.set_progress_label("Starting".into());
    ui.set_result_text("".into());
    ui.set_show_defrag(false);
    ui.set_show_elevate(false);
    dismiss_clear_warning(ui);
    dismiss_convert_clear_warning(ui);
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

fn apply_auto_create(ui: &AppWindow, auto: &crate::cli::AutoCreate) {
    let index = match auto.kind {
        ImageKind::Hard => 1,
        ImageKind::Floppy => 2,
        ImageKind::Flash => 0,
    };
    ui.set_image_kind(index);
    if auto.kind == ImageKind::Floppy {
        ui.set_size_locked(true);
        ui.set_size_text("1.44 MB".into());
    } else {
        ui.set_size_locked(false);
        ui.set_size_text(auto.size_text.clone().into());
    }
    ui.set_folder(auto.directory.display().to_string().into());
    ui.set_file_stem(auto.stem.clone().into());
    ui.set_clear_space(auto.clear_space);
    refresh_create(ui);
}

fn current_filesystem(ui: &AppWindow) -> String {
    let folder = ui.get_folder().to_string();
    if folder.is_empty() {
        return String::new();
    }
    let directory = PathBuf::from(&folder);
    let kind = ImageKind::from_index(ui.get_image_kind());
    let stem = normalize_stem(ui.get_file_stem().as_str());
    let destination = directory.join(format!("{stem}.{}", kind.extension()));
    volume_facts(&directory, &destination)
        .map(|facts| facts.filesystem)
        .unwrap_or_default()
}

fn apply_fast_checkbox(ui: &AppWindow) {
    let choice = fast_create_choice(
        cfg!(windows),
        &current_filesystem(ui),
        elevation() == Elevation::Elevated,
    );
    ui.set_fast_create_enabled(choice.enabled);
    if !choice.enabled {
        ui.set_fast_create(choice.checked);
    }
}

fn use_fast_ntfs(ui: &AppWindow) -> bool {
    cfg!(windows) && elevation() == Elevation::Elevated && is_ntfs(&current_filesystem(ui))
}

/// Ask Windows to relaunch elevated with the current form. Returns true when
/// that succeeded and this process is exiting. A declined UAC prompt returns
/// false so the caller can zero-fill in this window.
fn request_fast_elevation(ui: &AppWindow) -> bool {
    if !cfg!(windows) || elevation() == Elevation::Elevated || !ui.get_fast_create() {
        return false;
    }
    if !is_ntfs(&current_filesystem(ui)) {
        return false;
    }
    let pending = crate::cli::AutoCreate {
        kind: ImageKind::from_index(ui.get_image_kind()),
        size_text: ui.get_size_text().to_string(),
        directory: PathBuf::from(ui.get_folder().to_string()),
        stem: ui.get_file_stem().to_string(),
        clear_space: ui.get_clear_space(),
    };
    match relaunch_elevated_with_args(&crate::cli::auto_create_args(&pending)) {
        Ok(()) => {
            let _ = ui.hide();
            let _ = slint::quit_event_loop();
            true
        }
        Err(_) => false,
    }
}

enum CheckFinished {
    Quiet,
    Status(String),
    Ready(StagedUpdate),
    Manual {
        version_tag: String,
        url: String,
        reason: String,
    },
}

fn begin_update_check(ui: &AppWindow, session: &Rc<Session>, manual: bool) {
    if !manual && !should_auto_update(crate::version()) {
        return;
    }
    {
        let mut slot = session.update.lock().unwrap_or_else(|err| err.into_inner());
        if slot.inflight {
            return;
        }
        slot.inflight = true;
    }
    ui.set_update_busy(true);
    ui.set_update_status("Checking…".into());
    let weak = ui.as_weak();
    let update = session.update.clone();
    std::thread::Builder::new()
        .name("iodd-update".to_string())
        .spawn(move || {
            let finished = run_update_check(manual, &weak);
            let _ = slint::invoke_from_event_loop(move || {
                let mut slot = update.lock().unwrap_or_else(|err| err.into_inner());
                slot.inflight = false;
                let Some(ui) = weak.upgrade() else { return };
                ui.set_update_busy(false);
                apply_update_result(&ui, &mut slot, finished, manual);
            });
        })
        .ok();
}

fn run_update_check(manual: bool, weak: &slint::Weak<AppWindow>) -> CheckFinished {
    let version = crate::version();
    let release = match fetch_latest(version) {
        Ok(release) => release,
        Err(err) => {
            if manual || matches!(err, crate::core::updater::UpdateError::Checksum) {
                return CheckFinished::Status(err.to_string());
            }
            return CheckFinished::Quiet;
        }
    };
    match compare_versions(version, release.version) {
        VersionRelation::NotARelease => {
            CheckFinished::Status(format!("Latest release: {}", release.version.tag()))
        }
        VersionRelation::Same | VersionRelation::CurrentIsNewer => {
            CheckFinished::Status("Up to date".into())
        }
        VersionRelation::UpdateAvailable => {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_update_status("Downloading…".into());
                }
            });
            match stage_release(version, &release) {
                Ok(StageOutcome::Ready(staged)) => CheckFinished::Ready(staged),
                Ok(StageOutcome::Manual {
                    version_tag,
                    url,
                    reason,
                }) => CheckFinished::Manual {
                    version_tag,
                    url,
                    reason,
                },
                Err(err) => {
                    if manual || matches!(err, crate::core::updater::UpdateError::Checksum) {
                        CheckFinished::Status(err.to_string())
                    } else {
                        CheckFinished::Quiet
                    }
                }
            }
        }
    }
}

fn apply_update_result(
    ui: &AppWindow,
    slot: &mut UpdateSlot,
    finished: CheckFinished,
    manual: bool,
) {
    match finished {
        CheckFinished::Quiet => {
            let status = ui.get_update_status().to_string();
            if status == "Checking…" || status == "Downloading…" {
                ui.set_update_status("".into());
            }
        }
        CheckFinished::Status(text) => {
            ui.set_update_status(text.into());
            ui.set_update_ready(false);
            ui.set_update_banner(false);
        }
        CheckFinished::Ready(staged) => {
            let banner = format!("Update {} ready", staged.version_tag);
            slot.release_url.clone_from(&staged.html_url);
            slot.staged = Some(staged);
            ui.set_update_banner_text(banner.into());
            ui.set_update_status("Update ready — Relaunch".into());
            ui.set_update_ready(true);
            ui.set_update_banner(true);
        }
        CheckFinished::Manual {
            version_tag,
            url,
            reason,
        } => {
            slot.release_url.clone_from(&url);
            slot.staged = None;
            ui.set_update_banner_text(format!("Update {version_tag} available").into());
            ui.set_update_status(reason.into());
            ui.set_update_ready(false);
            ui.set_update_banner(true);
            if manual {
                let _ = open_url(&url);
            }
        }
    }
}
