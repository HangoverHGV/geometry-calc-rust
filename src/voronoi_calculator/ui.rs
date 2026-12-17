use rfd::FileDialog;
use slint::{ComponentHandle, SharedString};

use super::{generate, is_capped, preview_path, stats, write_dxf, VoronoiParameters, MAX_CELLS, MAX_RELAX};
use crate::{AppWindow, VoronoiState};

const MSG_INFO: i32 = 0;
const MSG_WARN: i32 = 1;
const MSG_ERROR: i32 = 2;

pub fn setup_callbacks(ui: &AppWindow) {
    let state = ui.global::<VoronoiState>();

    let weak = ui.as_weak();
    state.on_recalculate(move || {
        if let Some(ui) = weak.upgrade() {
            recalculate(&ui);
        }
    });

    let weak = ui.as_weak();
    state.on_export_dxf(move || {
        if let Some(ui) = weak.upgrade() {
            export_dxf(&ui);
        }
    });

    recalculate(ui);
}

/// Rebuilds the preview and the summary line from the form.
fn recalculate(ui: &AppWindow) {
    let state = ui.global::<VoronoiState>();

    let params = match read_params(&state) {
        Ok(p) => p,
        Err(msg) => {
            state.set_preview_width(0.0);
            state.set_preview_height(0.0);
            state.set_preview_path(SharedString::new());
            state.set_hole_count(0);
            state.set_summary(msg.into());
            return;
        }
    };

    let pattern = generate(&params);
    let holes = &pattern.holes;
    state.set_preview_width(params.width as f32);
    state.set_preview_height(params.height as f32);
    state.set_preview_path(preview_path(holes, params.height).into());
    state.set_hole_count(holes.len() as i32);

    let summary = if holes.is_empty() {
        "No holes fit. Lower the margin, the space between cells, the corner radius \
         or the min hole width, or raise the cell size."
            .to_string()
    } else {
        let s = stats(holes, params.width, params.height);
        let mut text = format!(
            "{} × {} mm  ·  {} holes  ·  {:.1} % open area  ·  {:.2} m cut length",
            short_number(params.width),
            short_number(params.height),
            s.holes,
            s.open_area_pct,
            s.cut_length / 1000.0
        );
        if pattern.left_out > 0 {
            text.push_str(&format!("  ·  {} too small, left out", pattern.left_out));
        }
        if is_capped(&params) {
            text.push_str(&format!("  ·  capped at {MAX_CELLS} cells, raise the cell size"));
        }
        text
    };
    state.set_summary(summary.into());
}

fn export_dxf(ui: &AppWindow) {
    let state = ui.global::<VoronoiState>();

    let params = match read_params(&state) {
        Ok(p) => p,
        Err(msg) => {
            message(ui, MSG_WARN, format!("Cannot export: {msg}"));
            return;
        }
    };

    // Recomputed from the same parameters that drive the preview, so the
    // file always matches what's on screen.
    let holes = generate(&params).holes;
    if holes.is_empty() {
        message(
            ui,
            MSG_WARN,
            "Cannot export: no holes fit. Lower the margin, the space between cells, the corner radius or the min hole width.".into(),
        );
        return;
    }

    let chosen = FileDialog::new()
        .set_title("Export Voronoi pattern as DXF")
        .set_file_name(format!(
            "voronoi_{}x{}.dxf",
            short_number(params.width),
            short_number(params.height)
        ))
        .add_filter("DXF Files", &["dxf", "DXF"])
        .add_filter("All Files", &["*"])
        .save_file();

    // User cancelled the dialog — stay silent, that's not an error.
    let Some(mut path) = chosen else {
        return;
    };

    // Some platforms/filters don't append the extension for you.
    if path.extension().is_none() {
        path.set_extension("dxf");
    }

    match write_dxf(&path, &holes, params.width, params.height, state.get_include_outline()) {
        Ok(()) => message(
            ui,
            MSG_INFO,
            format!(
                "Exported {} holes, sheet {} × {} mm, to {}",
                holes.len(),
                short_number(params.width),
                short_number(params.height),
                path.to_string_lossy()
            ),
        ),
        Err(e) => message(ui, MSG_ERROR, format!("Failed to write DXF: {e}")),
    }
}

/// Reads and checks the form. `Err` holds the text shown instead of the
/// preview.
fn read_params(state: &VoronoiState) -> Result<VoronoiParameters, String> {
    let width = parse_mm(&state.get_sheet_width());
    let height = parse_mm(&state.get_sheet_height());
    let (width, height) = match (width, height) {
        (Some(Some(w)), Some(Some(h))) => (w, h),
        (None, _) | (_, None) => return Err("Enter the sheet width and height.".into()),
        _ => return Err("Width and height must be numbers.".into()),
    };
    if width <= 0.0 || height <= 0.0 {
        return Err("Width and height must be greater than 0.".into());
    }

    let cell_size = required(&state.get_cell_size(), "Cell size")?;
    if cell_size <= 0.0 {
        return Err("Cell size must be greater than 0.".into());
    }

    Ok(VoronoiParameters {
        width,
        height,
        cell_size,
        space: optional(&state.get_space(), "Space between cells")?,
        margin: optional(&state.get_margin(), "Margin")?,
        corner_radius: optional(&state.get_corner_radius(), "Corner radius")?,
        min_hole: optional(&state.get_min_hole(), "Min hole size")?,
        relax: (state.get_relax().round().max(0.0) as u32).min(MAX_RELAX),
        seed: state.get_seed().round().max(0.0) as u64,
    })
}

/// `None` for an empty field, `Some(None)` for text that isn't a number.
/// Accepts a decimal comma (`2,5`) as well as a dot.
fn parse_mm(text: &str) -> Option<Option<f64>> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    Some(t.replace(',', ".").parse::<f64>().ok().filter(|v| v.is_finite()))
}

fn required(text: &str, name: &str) -> Result<f64, String> {
    match parse_mm(text) {
        None => Err(format!("Enter the {}.", name.to_lowercase())),
        Some(None) => Err(format!("{name} must be a number.")),
        Some(Some(v)) => Ok(v),
    }
}

/// Empty means 0. Negative values are rejected.
fn optional(text: &str, name: &str) -> Result<f64, String> {
    match parse_mm(text) {
        None => Ok(0.0),
        Some(None) => Err(format!("{name} must be a number.")),
        Some(Some(v)) if v < 0.0 => Err(format!("{name} can't be negative.")),
        Some(Some(v)) => Ok(v),
    }
}

/// `600` instead of `600.0`, `12.5` stays `12.5`.
fn short_number(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn message(ui: &AppWindow, kind: i32, text: String) {
    ui.invoke_trigger_backend_message(kind, text.into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_comma_and_dot() {
        assert_eq!(parse_mm("2,5"), Some(Some(2.5)));
        assert_eq!(parse_mm(" 600 "), Some(Some(600.0)));
        assert_eq!(parse_mm(""), None);
        assert_eq!(parse_mm("abc"), Some(None));
    }

    #[test]
    fn optional_fields() {
        assert_eq!(optional("", "Margin"), Ok(0.0));
        assert!(optional("-1", "Margin").is_err());
        assert_eq!(optional("3,5", "Margin"), Ok(3.5));
    }

    #[test]
    fn file_name_numbers() {
        assert_eq!(short_number(600.0), "600");
        assert_eq!(short_number(12.5), "12.5");
    }
}
