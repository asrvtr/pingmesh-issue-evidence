//! The page frame shared by views added after the Matrix: the document
//! head, the theme and the VULTR header. (The Matrix and the Probe list
//! write their own copy of this.)

use std::fmt::Write;

use crate::html::{CSS, LOGO_URL, esc};

/// Starts a page: the document head with the theme, and the header up to
/// the opening of its controls. The caller writes the controls (switches)
/// and then [`close_header`]. `refresh_secs`: reload the page after that
/// many seconds (a wall screen), as `<meta http-equiv="refresh">`.
pub(crate) fn open(title: &str, has_logo: bool, refresh_secs: Option<i64>) -> String {
    let refresh = match refresh_secs {
        Some(secs) => format!(r#"<meta http-equiv="refresh" content="{secs}">"#),
        None => String::new(),
    };
    let mut out = String::new();
    let _ = write!(
        out,
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">{refresh}
<title>{}</title>
<style>{CSS}</style></head><body>
<header class="top"><div class="brand">"#,
        esc(title)
    );
    if has_logo {
        let _ = write!(out, r#"<img src="{LOGO_URL}" alt="VULTR">"#);
    } else {
        out.push_str(r#"<span class="wm">VULTR</span>"#);
    }
    out.push_str(r#"<span class="prod">Pingmesh</span></div><div class="controls">"#);
    out
}

/// Ends the header opened by [`open`].
pub(crate) fn close_header(out: &mut String) {
    out.push_str("</div></header>\n");
}
