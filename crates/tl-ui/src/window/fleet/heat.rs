use gpui_kit::{Hsla, Rgba};
use tl_ui_base::theme::{TlTheme, derived::heat};

fn luminance(color: Hsla) -> f32 {
    let c = Rgba::from(color);
    let linear = |v: f32| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

fn contrast(bg: Hsla, text: Hsla) -> f32 {
    let a = luminance(bg);
    let b = luminance(bg.blend(text));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

pub(super) fn colors(theme: &TlTheme, selected: bool, pct: u8, intensity: u8) -> (Hsla, Hsla) {
    let normal = theme.text_primary;
    let active = theme.text_selected_primary;
    let (base, tokens) = if selected {
        (theme.window_bg.blend(theme.row_selected), [active, normal])
    } else {
        (theme.window_bg, [normal, active])
    };
    let at = |step| {
        let bg = heat(base, theme.value_heat, f32::from(step), 100., intensity);
        tokens
            .into_iter()
            .find(|&fg| contrast(bg, fg) >= 4.5)
            .map(|fg| (bg, fg))
    };
    if let Some(pair) = at(pct) {
        return pair;
    }
    // Bound the work even when selection leaves little room for a tint.
    let mut best = at(0).unwrap_or((base, tokens[0]));
    let (mut low, mut high) = (0, pct);
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        if let Some(pair) = at(mid) {
            best = pair;
            low = mid;
        } else {
            high = mid;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use tl_ui_base::theme::{builtin, tests::test_theme};

    #[test]
    fn composited_heat_steps_meet_contrast_floor() {
        let themes = builtin::load();
        for name in ["Default Dark", "Default Light"] {
            let def = themes.iter().find(|d| d.name.as_ref() == name).unwrap();
            let theme = TlTheme::from_def(
                def,
                &test_theme(def.effective_mode()),
                &Default::default(),
                true,
                1,
            );
            for selected in [false, true] {
                let base = if selected {
                    theme.window_bg.blend(theme.row_selected)
                } else {
                    theme.window_bg
                };
                for pct in 0..=100 {
                    let (bg, fg) = colors(&theme, selected, pct, 100);
                    assert!([theme.text_primary, theme.text_selected_primary].contains(&fg));
                    let painted = base.blend(bg);
                    assert!(
                        contrast(painted, fg) >= 4.5,
                        "{name} selected={selected} {pct}%"
                    );
                    let full = heat(base, theme.value_heat, f32::from(pct), 100., 100);
                    if [theme.text_primary, theme.text_selected_primary]
                        .into_iter()
                        .any(|token| contrast(full, token) >= 4.5)
                    {
                        assert_eq!(bg, full);
                    }
                }
            }
        }
    }
}
