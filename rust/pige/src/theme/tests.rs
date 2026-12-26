use super::*;

#[test]
fn the_scrollbar_is_slim_when_visible_and_hidden_when_idle() {
    use iced::widget::scrollable::{Direction, Scrollbar};
    let width = active().metrics.scrollbar_width;
    assert_eq!(
        vertical_scrollbar(false),
        Direction::Vertical(Scrollbar::hidden())
    );
    assert_eq!(
        vertical_scrollbar(true),
        Direction::Vertical(
            Scrollbar::new()
                .width(width)
                .scroller_width(width)
                .margin(2.0)
        )
    );
}

#[test]
fn light_and_dark_palettes_are_complete_and_distinct() {
    let light = palette(false);
    let dark = palette(true);
    assert_ne!(light.surface, dark.surface);
    assert_ne!(light.on_surface, light.surface);
    assert_ne!(dark.on_surface, dark.surface);
}

#[test]
fn spacing_scale_is_monotonic() {
    let p = palette(true);
    assert!(p.space.xs < p.space.sm && p.space.sm < p.space.md && p.space.md < p.space.lg);
}

#[test]
fn both_schemes_carry_every_token() {
    for dark in [false, true] {
        let p = palette(dark);
        for token in [
            p.background,
            p.surface,
            p.surface_container,
            p.surface_container_high,
            p.surface_container_highest,
            p.on_surface,
            p.on_surface_variant,
            p.outline,
            p.outline_variant,
            p.primary,
            p.on_primary,
            p.primary_container,
            p.on_primary_container,
            p.secondary_container,
            p.on_secondary_container,
            p.error,
            p.on_error,
            p.error_container,
            p.on_error_container,
            p.inverse_surface,
            p.on_inverse_surface,
            p.on_light,
            p.on_dark,
            p.scrim,
            p.shadow,
        ] {
            assert!(!token.a.is_nan(), "token alpha must be finite");
        }
        assert!(p.radius.xs < p.radius.sm);
        assert!(p.radius.sm < p.radius.md);
        assert!(p.radius.md < p.radius.lg);
        assert!(p.radius.lg < p.radius.xl);
        assert!(p.metrics.app_bar_height > 0.0);
    }
}

#[test]
fn chrome_type_scale_is_fixed_material_sizes() {
    let p = palette(true);
    let title = p.role(TextRole::TitleLarge);
    assert_eq!(title.size, 22.0);
    assert_eq!(title.line_height, 28.0);
    assert_eq!(title.font.weight, Weight::Normal);
    let label = p.role(TextRole::LabelLarge);
    assert_eq!(label.size, 14.0);
    assert_eq!(label.font.weight, Weight::Medium);
    assert_eq!(label.font.family, iced_android::DEFAULT_FONT.family);
}

#[test]
fn contrast_text_is_readable_on_both_extremes() {
    let p = palette(true);
    assert_eq!(p.on_color(Color::WHITE), Color::from_rgb8(0x1d, 0x1b, 0x20));
    assert_eq!(p.on_color(Color::BLACK), Color::from_rgb8(0xff, 0xff, 0xff));
}

#[test]
fn account_hex_colours_parse_and_reject_junk() {
    assert_eq!(
        parse_hex_color("#7c4dff"),
        Some(Color::from_rgb8(0x7c, 0x4d, 0xff))
    );
    assert_eq!(parse_hex_color("7c4dff"), None);
    assert_eq!(parse_hex_color("#xyzxyz"), None);
    assert_eq!(parse_hex_color("#12345"), None);
}

#[test]
fn active_palette_round_trips() {
    let previous = active();
    set_active(palette(false));
    assert!(!active().dark);
    set_active(previous);
}
