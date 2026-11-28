//! Find files by name, size and date: the folders and name patterns as in every tool, plus
//! a size range and a «modified» range (with quick choices: today, this week…). The result is
//! a table sortable by any column, to open a file, show it in the explorer, copy the paths or
//! send the ticked ones to the trash (after asking).

use crate::fsops::{format_time, human_size};
use crate::i18n::tr;
use crate::sources::Sources;
use crate::theme;
use crate::tools::ToolEvent;
use eframe::egui::{self, Color32, FontId, RichText};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Most results kept, so a whole disk can't fill the memory.
const MAX_RESULTS: usize = 100_000;

#[derive(Clone)]
struct Hit {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    on: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum When {
    Any,
    Today,
    Week,
    Month,
    Year,
    OlderYear,
    Range,
}

impl When {
    const ALL: [When; 7] = [When::Any, When::Today, When::Week, When::Month, When::Year, When::OlderYear, When::Range];
    fn label(self) -> &'static str {
        match self {
            When::Any => tr("Cualquier fecha"),
            When::Today => tr("Hoy"),
            When::Week => tr("Últimos 7 días"),
            When::Month => tr("Últimos 30 días"),
            When::Year => tr("Último año"),
            When::OlderYear => tr("Hace más de un año"),
            When::Range => tr("Entre fechas"),
        }
    }
}

/// «2024-05-31» (or 31/05/2024) as the start of that day, local time.
fn parse_day(s: &str) -> Option<SystemTime> {
    let s = s.trim();
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").or_else(|_| chrono::NaiveDate::parse_from_str(s, "%d/%m/%Y")).ok()?;
    d.and_hms_opt(0, 0, 0)?.and_local_timezone(chrono::Local).single().map(SystemTime::from)
}

/// The size typed by the person in MB (decimals allowed), as bytes.
fn parse_mb(s: &str) -> Option<u64> {
    let v: f64 = s.trim().replace(',', ".").parse().ok()?;
    (v >= 0.0).then_some((v * 1024.0 * 1024.0) as u64)
}

#[derive(Clone)]
struct Limits {
    min: Option<u64>,
    max: Option<u64>,
    after: Option<SystemTime>,
    before: Option<SystemTime>,
}

impl Limits {
    fn keeps(&self, size: u64, t: Option<SystemTime>) -> bool {
        self.min.is_none_or(|m| size >= m)
            && self.max.is_none_or(|m| size <= m)
            && self.after.is_none_or(|a| t.is_some_and(|t| t >= a))
            && self.before.is_none_or(|b| t.is_some_and(|t| t < b))
    }
}

pub struct FindTool {
    src: Sources,
    min_mb: String,
    max_mb: String,
    when: When,
    from: String,
    to: String,
    hits: Vec<Hit>,
    truncated: bool,
    /// Column (0 name, 1 folder, 2 size, 3 date) and whether it goes down.
    sort: (u8, bool),
    filter: String,
    rx: Option<Receiver<(Vec<Hit>, bool)>>,
    cancel: Arc<AtomicBool>,
    status: Option<(String, bool)>,
    fold_form: Option<bool>,
    confirm_trash: bool,
}

impl FindTool {
    pub fn new(targets: Vec<PathBuf>, base: PathBuf) -> FindTool {
        let start = if targets.is_empty() { vec![base] } else { targets };
        FindTool {
            src: Sources::new("find_src", start),
            min_mb: String::new(),
            max_mb: String::new(),
            when: When::Any,
            from: String::new(),
            to: String::new(),
            hits: vec![],
            truncated: false,
            sort: (2, true),
            filter: String::new(),
            rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
            status: None,
            fold_form: None,
            confirm_trash: false,
        }
    }

    /// Searches the folder at once, for trying the tool (`--find`).
    pub fn demo(&mut self, dir: &Path) {
        self.src.items = vec![dir.to_path_buf()];
        self.start();
    }

    fn limits(&self) -> Result<Limits, String> {
        let mb = |s: &str| if s.trim().is_empty() { Ok(None) } else { parse_mb(s).map(Some).ok_or_else(|| tr("El tamaño debe ser un número de MB, por ejemplo 1,5.").to_string()) };
        let now = SystemTime::now();
        let ago = |days: u64| now.checked_sub(Duration::from_secs(days * 86_400));
        let today = chrono::Local::now().date_naive().and_hms_opt(0, 0, 0).and_then(|d| d.and_local_timezone(chrono::Local).single()).map(SystemTime::from);
        let (after, before) = match self.when {
            When::Any => (None, None),
            When::Today => (today, None),
            When::Week => (ago(7), None),
            When::Month => (ago(30), None),
            When::Year => (ago(365), None),
            When::OlderYear => (None, ago(365)),
            When::Range => {
                let day = |s: &str| if s.trim().is_empty() { Ok(None) } else { parse_day(s).map(Some).ok_or_else(|| tr("Escribe las fechas como AAAA-MM-DD o DD/MM/AAAA.").to_string()) };
                // «Hasta» includes that whole day.
                (day(&self.from)?, day(&self.to)?.map(|t| t + Duration::from_secs(86_400)))
            }
        };
        Ok(Limits { min: mb(&self.min_mb)?, max: mb(&self.max_mb)?, after, before })
    }

    fn start(&mut self) {
        if self.src.items.is_empty() {
            self.status = Some((tr("Añade al menos una carpeta.").to_string(), true));
            return;
        }
        let (limits, filters) = match (self.limits(), self.src.filters()) {
            (Ok(l), Ok(f)) => (l, f),
            (Err(e), _) | (_, Err(e)) => {
                self.status = Some((e, true));
                return;
            }
        };
        let (items, recursive, hidden) = (self.src.items.clone(), self.src.recursive, self.src.hidden);
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let (files, _) = crate::sources::collect_files(&items, &filters, recursive, hidden, &cancel);
            let mut out = vec![];
            let mut truncated = false;
            for p in files {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(m) = fs::metadata(&p) else { continue };
                let t = m.modified().ok();
                if limits.keeps(m.len(), t) {
                    if out.len() >= MAX_RESULTS {
                        truncated = true;
                        break;
                    }
                    out.push(Hit { path: p, size: m.len(), modified: t, on: false });
                }
            }
            let _ = tx.send((out, truncated));
        });
        self.rx = Some(rx);
        self.status = None;
        self.confirm_trash = false;
    }

    fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        let Ok((hits, truncated)) = rx.try_recv() else { return };
        self.rx = None;
        let total: u64 = hits.iter().map(|h| h.size).sum();
        self.status = Some((trf!("{} archivo(s) · {}", hits.len(), human_size(total)), false));
        self.hits = hits;
        self.truncated = truncated;
        self.sort_hits();
        if !self.hits.is_empty() {
            self.fold_form = Some(false);
        }
    }

    fn sort_hits(&mut self) {
        let (col, down) = self.sort;
        let name = |h: &Hit| h.path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        match col {
            0 => self.hits.sort_by_key(name),
            1 => self.hits.sort_by(|a, b| a.path.parent().cmp(&b.path.parent()).then_with(|| name(a).cmp(&name(b)))),
            2 => self.hits.sort_by_key(|h| h.size),
            _ => self.hits.sort_by_key(|h| h.modified),
        }
        if down {
            self.hits.reverse();
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, events: &mut Vec<ToolEvent>, selection: &[PathBuf], cwd: &Path) {
        self.poll();
        let busy = self.rx.is_some();
        egui::CollapsingHeader::new(RichText::new(tr("DÓNDE Y QUÉ BUSCAR")).small().strong().color(theme::p().sub)).id_salt("find_form").open(self.fold_form.take()).default_open(true).show(ui, |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                self.src.ui(ui, selection, cwd, tr("CARPETAS"));
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    crate::ui_kit::label(ui, tr("Tamaño"));
                    ui.label(tr("de"));
                    ui.add(egui::TextEdit::singleline(&mut self.min_mb).hint_text("0").desired_width(70.0));
                    ui.label(tr("a"));
                    ui.add(egui::TextEdit::singleline(&mut self.max_mb).hint_text("∞").desired_width(70.0));
                    ui.label("MB");
                    for (label, min) in [("> 10 MB", "10"), ("> 100 MB", "100"), ("> 1 GB", "1024")] {
                        if ui.small_button(label).clicked() {
                            self.min_mb = min.into();
                            self.max_mb.clear();
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    crate::ui_kit::label(ui, tr("Modificado"));
                    egui::ComboBox::from_id_salt("find_when").selected_text(self.when.label()).show_ui(ui, |ui| {
                        for w in When::ALL {
                            ui.selectable_value(&mut self.when, w, w.label());
                        }
                    });
                    if self.when == When::Range {
                        ui.label(tr("desde"));
                        ui.add(egui::TextEdit::singleline(&mut self.from).hint_text("2024-01-01").desired_width(100.0));
                        ui.label(tr("hasta"));
                        ui.add(egui::TextEdit::singleline(&mut self.to).hint_text("2024-12-31").desired_width(100.0));
                    }
                });
            });
        });
        ui.horizontal(|ui| {
            let btn = egui::Button::new(RichText::new(tr("🔍 Buscar")).color(Color32::WHITE).strong()).fill(theme::accent());
            if ui.add_enabled(!busy, btn).clicked() {
                self.start();
            }
            if busy {
                ui.spinner();
                if ui.button(tr("Cancelar")).clicked() {
                    self.cancel.store(true, Ordering::Relaxed);
                }
                ui.ctx().request_repaint_after(Duration::from_millis(150));
            } else if let Some((s, err)) = &self.status {
                ui.label(RichText::new(s).color(if *err { theme::p().danger } else { theme::p().ok }));
            }
        });
        if busy || self.hits.is_empty() {
            return;
        }
        if self.truncated {
            ui.label(RichText::new(trf!("Hay demasiados: se muestran los primeros {}. Afina la búsqueda.", MAX_RESULTS)).small().color(theme::p().danger));
        }
        ui.separator();
        self.results_ui(ui, events);
    }

    fn results_ui(&mut self, ui: &mut egui::Ui, events: &mut Vec<ToolEvent>) {
        let ticked = self.hits.iter().filter(|h| h.on).count();
        ui.horizontal_wrapped(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text(tr("🔍 Filtrar por ruta")).desired_width(180.0));
            if ui.small_button(tr("Marcar todos")).clicked() {
                self.hits.iter_mut().for_each(|h| h.on = true);
            }
            if ui.small_button(tr("Desmarcar todos")).clicked() {
                self.hits.iter_mut().for_each(|h| h.on = false);
            }
            let some: Vec<&Hit> = if ticked > 0 { self.hits.iter().filter(|h| h.on).collect() } else { self.hits.iter().collect() };
            if ui.button(if ticked > 0 { trf!("📋 Copiar {} ruta(s)", ticked) } else { tr("📋 Copiar todas las rutas").to_string() }).clicked() {
                events.push(ToolEvent::Clipboard(some.iter().map(|h| h.path.to_string_lossy().to_string()).collect::<Vec<_>>().join("\n")));
            }
            let trash = egui::Button::new(RichText::new(trf!("🗑 Papelera ({})", ticked)).color(Color32::WHITE)).fill(theme::p().danger);
            if ui.add_enabled(ticked > 0, trash).clicked() {
                self.confirm_trash = true;
            }
        });
        if self.confirm_trash {
            let size: u64 = self.hits.iter().filter(|h| h.on).map(|h| h.size).sum();
            egui::Frame::new().fill(theme::p().danger.gamma_multiply(0.12)).stroke(egui::Stroke::new(1.0_f32, theme::p().danger)).corner_radius(6.0).inner_margin(10.0).show(ui, |ui| {
                ui.label(RichText::new(trf!("¿Mover {} archivo(s) ({}) a la papelera?", ticked, human_size(size))).strong());
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(RichText::new(tr("Sí, a la papelera")).color(Color32::WHITE)).fill(theme::p().danger)).clicked() {
                        let (mut ok, mut bad) = (0, 0);
                        self.hits.retain(|h| {
                            if !h.on {
                                return true;
                            }
                            if trash::delete(&h.path).is_ok() {
                                ok += 1;
                                false
                            } else {
                                bad += 1;
                                true
                            }
                        });
                        self.status = Some((trf!("{} archivo(s) en la papelera · {} con error", ok, bad), bad > 0));
                        self.confirm_trash = false;
                        events.push(ToolEvent::Reload);
                    }
                    if ui.button(tr("Cancelar")).clicked() {
                        self.confirm_trash = false;
                    }
                });
            });
        }
        // Header: click a column to sort by it (again to reverse).
        let widths = [300.0, 360.0, 100.0, 140.0];
        let mut resort = None;
        ui.horizontal(|ui| {
            ui.add_space(28.0);
            for (k, title) in [tr("Nombre"), tr("Carpeta"), tr("Tamaño"), tr("Modificado")].into_iter().enumerate() {
                let arrow = if self.sort.0 == k as u8 { if self.sort.1 { " ⏷" } else { " ⏶" } } else { "" };
                crate::checksum::cell(ui, widths[k], 20.0, |ui| {
                    if ui.add(egui::Label::new(RichText::new(format!("{title}{arrow}")).small().strong().color(theme::p().sub)).sense(egui::Sense::click())).on_hover_text(tr("Ordenar por esta columna")).clicked() {
                        resort = Some(k as u8);
                    }
                });
            }
        });
        if let Some(k) = resort {
            self.sort = if self.sort.0 == k { (k, !self.sort.1) } else { (k, k >= 2) };
            self.sort_hits();
        }
        let q = self.filter.to_lowercase();
        let view: Vec<usize> = (0..self.hits.len()).filter(|&i| q.is_empty() || self.hits[i].path.to_string_lossy().to_lowercase().contains(&q)).collect();
        let roots = self.src.items.clone();
        let mut action: Option<(u8, PathBuf)> = None;
        egui::ScrollArea::both().id_salt("find_rows").auto_shrink([false, false]).show_rows(ui, 24.0, view.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for &i in &view[range] {
                let h = &mut self.hits[i];
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width().max(28.0 + widths.iter().sum::<f32>()), 24.0), egui::Sense::click());
                if h.on {
                    ui.painter().rect_filled(rect, 3.0, theme::accent().gamma_multiply(0.15));
                } else if resp.hovered() {
                    ui.painter().rect_filled(rect, 3.0, theme::p().hover);
                } else if i % 2 == 1 {
                    ui.painter().rect_filled(rect, 0.0, theme::p().stripe);
                }
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(egui::Layout::left_to_right(egui::Align::Center)));
                child.checkbox(&mut h.on, "");
                let name = h.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let folder = h.path.parent().map(|p| roots.iter().find_map(|r| p.strip_prefix(r).ok().map(|x| x.to_string_lossy().to_string())).unwrap_or_else(|| p.to_string_lossy().to_string())).unwrap_or_default();
                let p = ui.painter();
                let x = rect.left() + 28.0;
                p.text(egui::pos2(x, rect.center().y), egui::Align2::LEFT_CENTER, name, FontId::proportional(14.0), theme::p().text);
                p.text(egui::pos2(x + widths[0], rect.center().y), egui::Align2::LEFT_CENTER, if folder.is_empty() { "." } else { folder.as_str() }, FontId::proportional(13.0), theme::p().sub);
                p.text(egui::pos2(x + widths[0] + widths[1] + widths[2] - 10.0, rect.center().y), egui::Align2::RIGHT_CENTER, human_size(h.size), FontId::monospace(13.0), theme::p().text);
                p.text(egui::pos2(x + widths[0] + widths[1] + widths[2], rect.center().y), egui::Align2::LEFT_CENTER, format_time(h.modified), FontId::proportional(13.0), theme::p().sub);
                let resp = resp.on_hover_text(h.path.to_string_lossy());
                if resp.double_clicked() {
                    action = Some((1, h.path.clone()));
                } else if resp.clicked() {
                    h.on = !h.on;
                }
                resp.context_menu(|ui| {
                    if ui.button(tr("Abrir con la aplicación predeterminada")).clicked() {
                        action = Some((1, h.path.clone()));
                        ui.close_menu();
                    }
                    if ui.button(tr("Ir a la carpeta")).clicked() {
                        action = Some((0, h.path.parent().map(Path::to_path_buf).unwrap_or_default()));
                        ui.close_menu();
                    }
                    if ui.button(tr("Copiar ruta")).clicked() {
                        ui.ctx().copy_text(h.path.to_string_lossy().to_string());
                        ui.close_menu();
                    }
                });
            }
        });
        match action {
            Some((0, p)) => events.push(ToolEvent::Navigate(p)),
            Some((_, p)) => {
                if let Err(e) = crate::fsops::open_with_system(&p) {
                    self.status = Some((trf!("No se pudo abrir «{}»: {}", p.display(), e), true));
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_dates_are_read_and_kept_by_the_limits() {
        assert_eq!(parse_mb("1,5"), Some(1_572_864));
        assert_eq!(parse_mb("x"), None);
        assert!(parse_day("2024-05-31").is_some() && parse_day("31/05/2024") == parse_day("2024-05-31"));
        assert!(parse_day("31-05").is_none());
        let now = SystemTime::now();
        let l = Limits { min: Some(10), max: Some(100), after: now.checked_sub(Duration::from_secs(3600)), before: None };
        assert!(l.keeps(50, Some(now)));
        assert!(!l.keeps(5, Some(now)) && !l.keeps(500, Some(now)), "outside the size range");
        assert!(!l.keeps(50, now.checked_sub(Duration::from_secs(7200))), "too old");
        assert!(!l.keeps(50, None), "no date when a date is asked for");
    }
}
