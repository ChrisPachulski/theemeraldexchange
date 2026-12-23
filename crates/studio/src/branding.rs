//! Per-tenant look. Everything here is tenant-supplied, so everything is
//! validated on the way in AND again on the way out: colours are `#rrggbb`,
//! fonts are keys into a fixed list, links are plain `https://` URLs. Nothing
//! tenant-written is ever placed into HTML or CSS as free text.

use crate::db::{Branding, BrandingPatch, normalize_email};
use crate::error::ApiError;

/// Font key -> CSS font stack. Tenants pick a key; they never write CSS.
pub const SAFE_FONTS: &[(&str, &str)] = &[
    (
        "system",
        "system-ui, -apple-system, 'Segoe UI', Roboto, sans-serif",
    ),
    ("serif", "Georgia, 'Times New Roman', serif"),
    (
        "humanist",
        "Seravek, 'Gill Sans Nova', Ubuntu, Calibri, sans-serif",
    ),
    (
        "geometric",
        "Avenir, Montserrat, Corbel, 'URW Gothic', sans-serif",
    ),
    (
        "slab",
        "Rockwell, 'Rockwell Nova', 'Roboto Slab', 'DejaVu Serif', serif",
    ),
    (
        "mono",
        "ui-monospace, 'Cascadia Code', Menlo, Consolas, monospace",
    ),
    (
        "rounded",
        "ui-rounded, 'Hiragino Maru Gothic ProN', Quicksand, Comfortaa, sans-serif",
    ),
];

pub fn is_hex_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn font_stack(key: &str) -> &'static str {
    SAFE_FONTS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| *v)
        .unwrap_or(SAFE_FONTS[0].1)
}

/// A link we are willing to render as an `href`: https only, no credentials,
/// no characters that could break out of an attribute or a CSS string.
pub fn is_safe_https_url(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    s.len() <= 300
        && !host.is_empty()
        && host.contains('.')
        && !host.contains('@')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b':')
        && s.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(b, b'"' | b'\'' | b'<' | b'>' | b'\\' | b'`' | b'(' | b')')
        })
}

fn text(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

fn opt_url(v: &str, field: &'static str) -> Result<Option<String>, ApiError> {
    let v = v.trim();
    if v.is_empty() {
        return Ok(None);
    }
    if !is_safe_https_url(v) {
        return Err(ApiError::BadRequest(field));
    }
    Ok(Some(v.to_string()))
}

/// Apply a patch to the current record, rejecting anything outside the rules.
pub fn apply_patch(mut cur: Branding, p: &BrandingPatch) -> Result<Branding, ApiError> {
    if let Some(v) = &p.display_name {
        let v = text(v, 80);
        if v.is_empty() {
            return Err(ApiError::BadRequest("display_name"));
        }
        cur.display_name = v;
    }
    if let Some(v) = &p.tagline {
        cur.tagline = text(v, 160);
    }
    for (value, slot, field) in [
        (&p.color_primary, &mut cur.color_primary, "color_primary"),
        (&p.color_accent, &mut cur.color_accent, "color_accent"),
        (&p.color_bg, &mut cur.color_bg, "color_bg"),
        (&p.color_text, &mut cur.color_text, "color_text"),
    ] {
        if let Some(v) = value {
            if !is_hex_color(v) {
                return Err(ApiError::BadRequest(field));
            }
            *slot = v.to_ascii_lowercase();
        }
    }
    if let Some(v) = &p.font {
        if !SAFE_FONTS.iter().any(|(k, _)| k == v) {
            return Err(ApiError::BadRequest("font"));
        }
        cur.font = v.clone();
    }
    if let Some(v) = &p.terms_url {
        cur.terms_url = opt_url(v, "terms_url")?;
    }
    if let Some(v) = &p.privacy_url {
        cur.privacy_url = opt_url(v, "privacy_url")?;
    }
    if let Some(v) = &p.support_email {
        cur.support_email = if v.trim().is_empty() {
            None
        } else {
            Some(normalize_email(v).ok_or(ApiError::BadRequest("support_email"))?)
        };
    }
    if let Some(v) = &p.catalogue_visibility {
        if v != "members" && v != "public" {
            return Err(ApiError::BadRequest("catalogue_visibility"));
        }
        cur.catalogue_visibility = v.clone();
    }
    if let Some(v) = &p.signup_mode {
        if v != "open" && v != "invite" {
            return Err(ApiError::BadRequest("signup_mode"));
        }
        cur.signup_mode = v.clone();
    }
    Ok(cur)
}

fn color_or<'a>(v: &'a str, default: &'static str) -> &'a str {
    if is_hex_color(v) { v } else { default }
}

/// The tenant's stylesheet. Only validated tokens are interpolated; a value
/// that somehow fails validation falls back to the default.
pub fn theme_css(b: &Branding) -> String {
    format!(
        ":root{{--primary:{};--accent:{};--bg:{};--text:{};--font:{};}}\n",
        color_or(&b.color_primary, "#0f766e"),
        color_or(&b.color_accent, "#f59e0b"),
        color_or(&b.color_bg, "#ffffff"),
        color_or(&b.color_text, "#111827"),
        font_stack(&b.font),
    )
}

/// Accepts PNG, JPEG or WebP by magic bytes. SVG is refused: it can carry script.
pub fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Branding {
        Branding {
            display_name: "X".into(),
            tagline: String::new(),
            color_primary: "#000000".into(),
            color_accent: "#000000".into(),
            color_bg: "#ffffff".into(),
            color_text: "#000000".into(),
            font: "system".into(),
            logo_mime: None,
            terms_url: None,
            privacy_url: None,
            support_email: None,
            catalogue_visibility: "members".into(),
            signup_mode: "open".into(),
        }
    }

    #[test]
    fn rejects_css_and_script_injection() {
        for bad in [
            "red",
            "#fff",
            "#12345g",
            "#000000;}body{background:url(https://evil.example/x)}",
            "expression(alert(1))",
        ] {
            let p = BrandingPatch {
                color_primary: Some(bad.into()),
                ..Default::default()
            };
            assert!(apply_patch(base(), &p).is_err(), "{bad}");
        }
        let p = BrandingPatch {
            font: Some("x; } * { display:none".into()),
            ..Default::default()
        };
        assert!(apply_patch(base(), &p).is_err());
        for bad in [
            "javascript:alert(1)",
            "http://example.com",
            "https://exa\"mple.com",
            "https://user@example.com/",
            "https://example.com/<script>",
            "data:text/html,x",
            "https://",
        ] {
            let p = BrandingPatch {
                terms_url: Some(bad.into()),
                ..Default::default()
            };
            assert!(apply_patch(base(), &p).is_err(), "{bad}");
        }
        let p = BrandingPatch {
            terms_url: Some("https://example.com/terms?x=1".into()),
            ..Default::default()
        };
        assert!(apply_patch(base(), &p).is_ok());
    }

    #[test]
    fn theme_never_emits_unvalidated_values() {
        let mut b = base();
        b.color_primary = "</style><script>alert(1)</script>".into();
        b.font = "evil".into();
        let css = theme_css(&b);
        assert!(!css.contains("script"));
        assert!(css.contains("--primary:#0f766e"));
        assert!(css.contains("system-ui"));
    }

    #[test]
    fn image_sniffing() {
        assert_eq!(
            sniff_image(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0]),
            Some("image/png")
        );
        assert_eq!(sniff_image(b"<svg onload=alert(1)>"), None);
    }
}
