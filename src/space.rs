//! Disk space: what takes up the room in a folder. Reads every folder below it in the
//! background, then shows its subfolders biggest first with a bar each, to go into one and
//! back out, the biggest files and the space by type of file. Opening, showing in the
//! explorer and moving to the trash are one click away (the trash asks first).

use crate::fsops::human_size;
use crate::i18n::tr;
use crate::roots::RootList;
use crate::theme;
use crate::tools::ToolEvent;
use eframe::egui::{self, Color32, FontId, RichText};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

/// Biggest files kept for the list.
const TOP_FILES: usize = 300;

#[derive(Default)]
struct Dir {
    name: String,
    path: PathBuf,
    /// Everything inside, subfolders included.
    size: u64,
    files: u64,
    /// Size of the files right in this folder (not in subfolders).
    own: u64,
    own_files: u64,
    dirs: Vec<Dir>,
}

#[derive(Default)]
struct Found {
    root: Dir,
    /// The biggest files, biggest first.
    big: Vec<(PathBuf, u64)>,
    /// Extension → (files, bytes).
    by_ext: HashMap<String, (u64, u64)>,
    errors: Vec<String>,
}

fn walk(path: &Path, f: &mut Found, seen: &AtomicUsize, cancel: &AtomicBool) -> Dir {
    let mut d = Dir { name: path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string_lossy().to_string()), path: path.to_path_buf(), ..Default::default() };
    let rd = match fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => {
            f.errors.push(format!("{}: {e}", path.display()));
            return d;
        }
    };
    for e in rd.flatten() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        // Links are not followed: they would count things twice or leave the folder.
        let Ok(m) = fs::symlink_metadata(e.path()) else { continue };
        seen.fetch_add(1, Ordering::Relaxed);
        if m.is_dir() {
            let sub = walk(&e.path(), f, seen, cancel);
            d.size += sub.size;
            d.files += sub.files;
            d.dirs.push(sub);
        } else if m.is_file() {
            let n = m.len();
            d.size += n;
            d.own += n;
            d.files += 1;
            d.own_files += 1;
            let ext = e.path().extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
            let t = f.by_ext.entry(ext).or_default();
            t.0 += 1;
            t.1 += n;
            if f.big.len() < TOP_FILES || n > f.big.last().map(|b| b.1).unwrap_or(0) {
                let at = f.big.partition_point(|b| b.1 >= n);
                f.big.insert(at, (e.path(), n));
                f.big.truncate(TOP_FILES);
            }
        }
    }
    d.dirs.sort_by_key(|x| std::cmp::Reverse(x.size));
    d
}

fn scan(root: &Path, seen: &AtomicUsize, cancel: &AtomicBool) -> Found {
    let mut f = Found::default();
    f.root = walk(root, &mut f, seen, cancel);
    f
}

pub struct SpaceTool {
    roots: RootList,
    found: Option<Found>,
    /// Where we are inside the tree: the index of each folder entered.
    at: Vec<usize>,
    tab: u8,
    rx: Option<Receiver<Found>>,
    seen: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    /// A file or folder waiting for «yes» to go to the trash.
    trash_ask: Option<PathBuf>,
    status: Option<(String, bool)>,
    fold_form: Option<bool>,
}

impl SpaceTool {
    pub fn new(targets: Vec<PathBuf>, base: PathBuf) -> SpaceTool {
        let first = targets.into_iter().find(|p| p.is_dir()).unwrap_or(base);
        SpaceTool {
            roots: RootList::new(vec![first], "space_roots"),
            found: None,
            at: vec![],
            tab: 0,
            rx: None,
            seen: Arc::new(AtomicUsize::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
            trash_ask: None,
            status: None,
            fold_form: None,
        }
    }

    /// Looks at a folder at once, for trying the tool (`--space`).
    pub fn demo(&mut self, dir: &Path) {
        self.roots = RootList::new(vec![dir.to_path_buf()], "space_roots");
        self.start();
    }

    fn start(&mut self) {
        let Some(root) = self.roots.roots.first().cloned() else {
            self.status = Some((tr("Elige una carpeta.").to_string(), true));
            return;
        };
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.seen = Arc::new(AtomicUsize::new(0));
        let (seen, cancel) = (self.seen.clone(), self.cancel.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(scan(&root, &seen, &cancel));
        });
        self.rx = Some(rx);
        self.status = None;
        self.trash_ask = None;
    }

    fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        let Ok(f) = rx.try_recv() else { return };
        let cancelled = self.cancel.load(Ordering::Relaxed);
        self.rx = None;
        self.status = Some(if cancelled { (tr("Cancelado: se muestra lo leído hasta ahora").to_string(), true) } else { (trf!("{} en {} archivo(s)", human_size(f.root.size), f.root.files), false) });
        self.found = Some(f);
        self.at.clear();
        self.fold_form = Some(false);
    }

    fn current(&self) -> Option<&Dir> {
        let mut d = &self.found.as_ref()?.root;
        for &i in &self.at {
            d = d.dirs.get(i)?;
        }
        Some(d)
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, events: &mut Vec<ToolEvent>, selection: &[PathBuf], cwd: &Path) {
        self.poll();
        let busy = self.rx.is_some();
        egui::CollapsingHeader::new(RichText::new(tr("QUÉ CARPETA ANALIZAR")).small().strong().color(theme::p().sub)).id_salt("space_form").open(self.fold_form.take()).default_open(true).show(ui, |ui| {
            ui.add_enabled_ui(!busy, |ui| self.roots.ui(ui, selection, cwd, tr("CARPETA")));
            if self.roots.roots.len() > 1 {
                ui.label(RichText::new(tr("Se analiza la primera carpeta de la lista.")).small().color(theme::p().muted));
            }
        });
        ui.horizontal(|ui| {
            let btn = egui::Button::new(RichText::new(tr("📊 Analizar")).color(Color32::WHITE).strong()).fill(theme::accent());
            if ui.add_enabled(!busy, btn).clicked() {
                self.start();
            }
            if busy {
                ui.spinner();
                ui.label(trf!("{} elementos leídos…", self.seen.load(Ordering::Relaxed)));
                if ui.button(tr("Cancelar")).clicked() {
                    self.cancel.store(true, Ordering::Relaxed);
                }
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(150));
            } else if let Some((s, err)) = &self.status {
                ui.label(RichText::new(s).color(if *err { theme::p().danger } else { theme::p().ok }));
            }
        });
        if self.found.is_none() || busy {
            return;
        }
        self.trash_ui(ui, events);
        ui.separator();
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, 0, tr("📁 Carpetas"));
            ui.selectable_value(&mut self.tab, 1, tr("Archivos más grandes"));
            ui.selectable_value(&mut self.tab, 2, tr("Por tipo"));
        });
        match self.tab {
            0 => self.folders_ui(ui, events),
            1 => self.files_ui(ui, events),
            _ => self.types_ui(ui),
        }
    }

    /// Breadcrumbs, then the current folder's subfolders biggest first, each with its bar.
    fn folders_ui(&mut self, ui: &mut egui::Ui, events: &mut Vec<ToolEvent>) {
        let mut go: Option<Vec<usize>> = None;
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!self.at.is_empty(), egui::Button::new(tr("⬆ Subir"))).clicked() {
                let mut up = self.at.clone();
                up.pop();
                go = Some(up);
            }
            // Each step of the path, to jump back to it.
            let mut d = &self.found.as_ref().unwrap().root;
            if ui.link(&d.name).clicked() {
                go = Some(vec![]);
            }
            for (k, &i) in self.at.iter().enumerate() {
                let Some(next) = d.dirs.get(i) else { break };
                d = next;
                ui.label("›");
                if ui.link(&d.name).clicked() {
                    go = Some(self.at[..=k].to_vec());
                }
            }
        });
        let Some(cur) = self.current() else { return };
        let total = cur.size.max(1);
        ui.label(RichText::new(trf!("{} · {} archivo(s) · {} carpeta(s)", human_size(cur.size), cur.files, cur.dirs.len())).strong());
        let rows: Vec<(Option<usize>, String, PathBuf, u64, u64)> = cur
            .dirs
            .iter()
            .enumerate()
            .map(|(i, d)| (Some(i), d.name.clone(), d.path.clone(), d.size, d.files))
            .chain((cur.own_files > 0).then(|| (None, tr("(archivos sueltos en esta carpeta)").to_string(), cur.path.clone(), cur.own, cur.own_files)))
            .collect();
        let mut rows = rows;
        rows.sort_by_key(|x| std::cmp::Reverse(x.3));
        let mut action: Option<(u8, PathBuf)> = None;
        egui::ScrollArea::vertical().id_salt(("space_rows", self.at.clone())).auto_shrink([false, false]).show_rows(ui, 30.0, rows.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (idx, name, path, size, files) in &rows[range] {
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 30.0), egui::Sense::click());
                if resp.hovered() {
                    ui.painter().rect_filled(rect, 4.0, theme::p().hover);
                }
                let frac = *size as f32 / total as f32;
                let bar = egui::Rect::from_min_size(rect.left_center() + egui::vec2(8.0, -7.0), egui::vec2(160.0, 14.0));
                let p = ui.painter();
                p.rect_filled(bar, 3.0, theme::p().stripe);
                p.rect_filled(egui::Rect::from_min_size(bar.min, egui::vec2(bar.width() * frac, bar.height())), 3.0, theme::accent().gamma_multiply(0.8));
                p.text(bar.right_center() + egui::vec2(10.0, 0.0), egui::Align2::LEFT_CENTER, format!("{:>5.1}%", frac * 100.0), FontId::monospace(12.0), theme::p().sub);
                p.text(bar.right_center() + egui::vec2(70.0, 0.0), egui::Align2::LEFT_CENTER, human_size(*size), FontId::monospace(13.0), theme::p().text);
                let icon = if idx.is_some() { "📁 " } else { "" };
                p.text(bar.right_center() + egui::vec2(170.0, 0.0), egui::Align2::LEFT_CENTER, format!("{icon}{name}"), FontId::proportional(14.0), if idx.is_some() { theme::p().text } else { theme::p().sub });
                p.text(rect.right_center() - egui::vec2(8.0, 0.0), egui::Align2::RIGHT_CENTER, trf!("{} archivo(s)", files), FontId::proportional(11.0), theme::p().muted);
                let resp = resp.on_hover_text(if idx.is_some() { tr("Clic: entrar en la carpeta · clic derecho: más opciones") } else { tr("Los archivos que están directamente aquí") });
                if resp.clicked() {
                    if let Some(i) = idx {
                        let mut down = self.at.clone();
                        down.push(*i);
                        go = Some(down);
                    }
                }
                resp.context_menu(|ui| {
                    if ui.button(tr("Ir a la carpeta")).clicked() {
                        action = Some((0, path.clone()));
                        ui.close_menu();
                    }
                    if ui.button(tr("Abrir con la aplicación predeterminada")).clicked() {
                        action = Some((1, path.clone()));
                        ui.close_menu();
                    }
                    if idx.is_some() && ui.button(tr("🗑 Mover a la papelera…")).clicked() {
                        action = Some((2, path.clone()));
                        ui.close_menu();
                    }
                });
            }
        });
        if let Some(g) = go {
            self.at = g;
        }
        self.act(action, events);
    }

    fn files_ui(&mut self, ui: &mut egui::Ui, events: &mut Vec<ToolEvent>) {
        let Some(f) = &self.found else { return };
        let root = f.root.path.clone();
        let big: Vec<(PathBuf, u64)> = f.big.iter().filter(|(p, _)| p.exists()).cloned().collect();
        ui.label(RichText::new(trf!("Los {} archivos más grandes", big.len())).small().color(theme::p().sub));
        let mut action: Option<(u8, PathBuf)> = None;
        egui::ScrollArea::both().id_salt("space_big").auto_shrink([false, false]).show_rows(ui, 26.0, big.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (p, n) in &big[range] {
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width().max(500.0), 26.0), egui::Sense::click());
                if resp.hovered() {
                    ui.painter().rect_filled(rect, 4.0, theme::p().hover);
                }
                let rel = p.strip_prefix(&root).unwrap_or(p).to_string_lossy().to_string();
                ui.painter().text(rect.left_center() + egui::vec2(8.0, 0.0), egui::Align2::LEFT_CENTER, human_size(*n), FontId::monospace(13.0), theme::accent());
                ui.painter().text(rect.left_center() + egui::vec2(110.0, 0.0), egui::Align2::LEFT_CENTER, rel, FontId::proportional(14.0), theme::p().text);
                let resp = resp.on_hover_text(tr("Doble clic: abrir · clic derecho: más opciones"));
                if resp.double_clicked() {
                    action = Some((1, p.clone()));
                }
                resp.context_menu(|ui| {
                    if ui.button(tr("Ir a la carpeta")).clicked() {
                        action = Some((0, p.parent().map(Path::to_path_buf).unwrap_or_default()));
                        ui.close_menu();
                    }
                    if ui.button(tr("Abrir con la aplicación predeterminada")).clicked() {
                        action = Some((1, p.clone()));
                        ui.close_menu();
                    }
                    if ui.button(tr("🗑 Mover a la papelera…")).clicked() {
                        action = Some((2, p.clone()));
                        ui.close_menu();
                    }
                });
            }
        });
        self.act(action, events);
    }

    fn types_ui(&mut self, ui: &mut egui::Ui) {
        let Some(f) = &self.found else { return };
        let total = f.root.size.max(1);
        let mut v: Vec<(&String, &(u64, u64))> = f.by_ext.iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1 .1));
        egui::ScrollArea::vertical().id_salt("space_types").auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("space_types_grid").num_columns(4).striped(true).spacing([20.0, 4.0]).show(ui, |ui| {
                for (ext, (n, b)) in v {
                    ui.label(if ext.is_empty() { tr("(sin extensión)").to_string() } else { format!(".{ext}") });
                    ui.label(RichText::new(human_size(*b)).monospace());
                    ui.label(RichText::new(format!("{:.1}%", *b as f32 * 100.0 / total as f32)).small().color(theme::p().sub));
                    ui.label(trf!("{} archivo(s)", n));
                    ui.end_row();
                }
            });
        });
    }

    /// 0 = show in the explorer, 1 = open, 2 = ask before moving to the trash.
    fn act(&mut self, action: Option<(u8, PathBuf)>, events: &mut Vec<ToolEvent>) {
        match action {
            Some((0, p)) => events.push(ToolEvent::Navigate(p)),
            Some((1, p)) => {
                if let Err(e) = crate::fsops::open_with_system(&p) {
                    self.status = Some((trf!("No se pudo abrir «{}»: {}", p.display(), e), true));
                }
            }
            Some((_, p)) => self.trash_ask = Some(p),
            None => {}
        }
    }

    fn trash_ui(&mut self, ui: &mut egui::Ui, events: &mut Vec<ToolEvent>) {
        let Some(p) = self.trash_ask.clone() else { return };
        egui::Frame::new().fill(theme::p().danger.gamma_multiply(0.12)).stroke(egui::Stroke::new(1.0_f32, theme::p().danger)).corner_radius(6.0).inner_margin(10.0).show(ui, |ui| {
            ui.label(RichText::new(trf!("¿Mover a la papelera «{}»?", p.display())).strong());
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(RichText::new(tr("Sí, a la papelera")).color(Color32::WHITE)).fill(theme::p().danger)).clicked() {
                    match trash::delete(&p) {
                        Ok(()) => {
                            self.status = Some((trf!("«{}» está en la papelera. Pulsa «Analizar» para actualizar los tamaños.", p.display()), false));
                            events.push(ToolEvent::Reload);
                        }
                        Err(e) => self.status = Some((trf!("No se pudo mover a la papelera: {}", e), true)),
                    }
                    self.trash_ask = None;
                }
                if ui.button(tr("Cancelar")).clicked() {
                    self.trash_ask = None;
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_add_up_and_the_biggest_come_first() {
        let d = std::env::temp_dir().join(format!("space-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("a/b")).unwrap();
        fs::create_dir_all(d.join("c")).unwrap();
        fs::write(d.join("suelto.txt"), vec![0u8; 10]).unwrap();
        fs::write(d.join("a/uno.bin"), vec![0u8; 100]).unwrap();
        fs::write(d.join("a/b/dos.bin"), vec![0u8; 1000]).unwrap();
        fs::write(d.join("c/tres.txt"), vec![0u8; 50]).unwrap();
        let f = scan(&d, &AtomicUsize::new(0), &AtomicBool::new(false));
        assert_eq!((f.root.size, f.root.files, f.root.own, f.root.own_files), (1160, 4, 10, 1));
        assert_eq!(f.root.dirs.iter().map(|x| (x.name.as_str(), x.size)).collect::<Vec<_>>(), [("a", 1100), ("c", 50)]);
        assert_eq!(f.big.iter().map(|b| b.1).collect::<Vec<_>>(), [1000, 100, 50, 10]);
        assert_eq!(f.by_ext["bin"], (2, 1100));
        fs::remove_dir_all(&d).unwrap();
    }
}
