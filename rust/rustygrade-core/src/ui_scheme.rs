//! Material 3 color scheme generation. Pure functions shared by the desktop app and the Android
//! port: this file and its golden test are kept identical in both repositories so one seed gives
//! one scheme everywhere.

use material_colors::color::Argb;
use material_colors::hct::Hct;
use material_colors::scheme::Scheme;
use material_colors::scheme::variant::SchemeTonalSpot;

use crate::covers::CoverPalette;

/// The Material 3 roles the apps draw with, as sRGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterialScheme {
    pub dark: bool,
    pub primary: [u8; 3],
    pub on_primary: [u8; 3],
    pub primary_container: [u8; 3],
    pub on_primary_container: [u8; 3],
    pub inverse_primary: [u8; 3],
    pub secondary: [u8; 3],
    pub on_secondary: [u8; 3],
    pub secondary_container: [u8; 3],
    pub on_secondary_container: [u8; 3],
    pub tertiary: [u8; 3],
    pub on_tertiary: [u8; 3],
    pub tertiary_container: [u8; 3],
    pub on_tertiary_container: [u8; 3],
    pub error: [u8; 3],
    pub on_error: [u8; 3],
    pub error_container: [u8; 3],
    pub on_error_container: [u8; 3],
    pub surface: [u8; 3],
    pub surface_dim: [u8; 3],
    pub surface_bright: [u8; 3],
    pub surface_container_lowest: [u8; 3],
    pub surface_container_low: [u8; 3],
    pub surface_container: [u8; 3],
    pub surface_container_high: [u8; 3],
    pub surface_container_highest: [u8; 3],
    pub on_surface: [u8; 3],
    pub on_surface_variant: [u8; 3],
    pub outline: [u8; 3],
    pub outline_variant: [u8; 3],
    pub inverse_surface: [u8; 3],
    pub inverse_on_surface: [u8; 3],
}

/// The seed a scheme is generated from: the cover's accent, or the fixed Orbit accent when the
/// cover has no usable hue.
pub fn scheme_seed(accent: [u8; 3], vivid: bool) -> [u8; 3] {
    if vivid {
        accent
    } else {
        CoverPalette::ORBIT_DEFAULT.accent
    }
}

/// Generates the Tonal Spot scheme of a cover accent.
pub fn material_scheme(accent: [u8; 3], vivid: bool, dark: bool) -> MaterialScheme {
    let [r, g, b] = scheme_seed(accent, vivid);
    let hct: Hct = Argb::new(255, r, g, b).into();
    let s: Scheme = SchemeTonalSpot::new(hct, dark, None).scheme.into();
    let c = |a: Argb| [a.red, a.green, a.blue];
    MaterialScheme {
        dark,
        primary: c(s.primary),
        on_primary: c(s.on_primary),
        primary_container: c(s.primary_container),
        on_primary_container: c(s.on_primary_container),
        inverse_primary: c(s.inverse_primary),
        secondary: c(s.secondary),
        on_secondary: c(s.on_secondary),
        secondary_container: c(s.secondary_container),
        on_secondary_container: c(s.on_secondary_container),
        tertiary: c(s.tertiary),
        on_tertiary: c(s.on_tertiary),
        tertiary_container: c(s.tertiary_container),
        on_tertiary_container: c(s.on_tertiary_container),
        error: c(s.error),
        on_error: c(s.on_error),
        error_container: c(s.error_container),
        on_error_container: c(s.on_error_container),
        surface: c(s.surface),
        surface_dim: c(s.surface_dim),
        surface_bright: c(s.surface_bright),
        surface_container_lowest: c(s.surface_container_lowest),
        surface_container_low: c(s.surface_container_low),
        surface_container: c(s.surface_container),
        surface_container_high: c(s.surface_container_high),
        surface_container_highest: c(s.surface_container_highest),
        on_surface: c(s.on_surface),
        on_surface_variant: c(s.on_surface_variant),
        outline: c(s.outline),
        outline_variant: c(s.outline_variant),
        inverse_surface: c(s.inverse_surface),
        inverse_on_surface: c(s.inverse_on_surface),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lin(v: u8) -> f64 {
        let v = f64::from(v) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    fn contrast(a: [u8; 3], b: [u8; 3]) -> f64 {
        let lum = |c: [u8; 3]| 0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2]);
        let (la, lb) = (lum(a), lum(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    fn hex(c: [u8; 3]) -> String {
        format!("{:02X}{:02X}{:02X}", c[0], c[1], c[2])
    }

    fn summary(s: &MaterialScheme) -> String {
        [
            s.primary,
            s.on_primary,
            s.primary_container,
            s.secondary_container,
            s.tertiary,
            s.surface,
            s.surface_container,
            s.surface_container_highest,
            s.on_surface,
            s.on_surface_variant,
            s.outline,
            s.error,
        ]
        .map(hex)
        .join(" ")
    }

    /// The Android port runs this same test: both must print the same colors.
    #[test]
    fn golden_schemes() {
        let cases = [
            (
                [0xFF, 0x6B, 0x35],
                true,
                "FFB59D 55200C 723520 5D4036 D6C68D 1A110F 271D1B 3D322F F1DFDA D8C2BB A08D87 FFB4AB",
                "8F4C35 FFFFFF FFDBD0 FFDBD0 6A5E2F FFF8F6 FCEAE5 F1DFDA 231917 53433F 85736E BA1A1A",
            ),
            (
                [0x3F, 0x8C, 0xFF],
                true,
                "ACC7FF 0D2F60 294677 3F4759 DDBCE0 111318 1E2025 33353A E2E2E9 C4C6D0 8E9099 FFB4AB",
                "425E91 FFFFFF D7E2FF DAE2F9 705574 F9F9FF EDEDF4 E2E2E9 1A1C20 44474E 74777F BA1A1A",
            ),
        ];
        for (seed, vivid, dark, light) in cases {
            assert_eq!(summary(&material_scheme(seed, vivid, true)), dark);
            assert_eq!(summary(&material_scheme(seed, vivid, false)), light);
        }
    }

    #[test]
    fn a_colorless_cover_uses_the_orbit_seed() {
        for dark in [true, false] {
            assert_eq!(
                material_scheme([0x80, 0x80, 0x80], false, dark),
                material_scheme(CoverPalette::ORBIT_DEFAULT.accent, true, dark)
            );
        }
    }

    #[test]
    fn text_is_readable_on_its_surface_for_many_seeds() {
        for i in 0..20u16 {
            let seed = [
                (i * 53 % 256) as u8,
                (i * 97 % 256) as u8,
                (i * 151 % 256) as u8,
            ];
            for dark in [true, false] {
                let s = material_scheme(seed, true, dark);
                for (fg, bg, min) in [
                    (s.on_surface, s.surface, 4.5),
                    (s.on_surface, s.surface_container_highest, 4.5),
                    (s.on_surface_variant, s.surface, 4.5),
                    (s.on_surface_variant, s.surface_container_high, 4.5),
                    (s.on_primary, s.primary, 4.5),
                    (s.on_secondary_container, s.secondary_container, 4.5),
                    (s.on_primary_container, s.primary_container, 4.5),
                    (s.primary, s.surface, 3.0),
                    (s.error, s.surface, 3.0),
                ] {
                    let c = contrast(fg, bg);
                    assert!(
                        c >= min,
                        "{seed:?} dark={dark}: {} on {} is {c:.2}",
                        hex(fg),
                        hex(bg)
                    );
                }
            }
        }
    }
}
