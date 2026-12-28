//! Seam 2: the server-rendered HTML Matrix, observed over HTTP next to the
//! JSON Matrix it must agree with.

mod support;

use scraper::{Html, Selector};
use support::*;

fn sel(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

/// What the HTML page shows for one Pair: its state label and p50 text.
struct ShownCell {
    state_attr: String,
    label: String,
    p50: Option<String>,
}

fn shown(page: &Html, src: &str, dst: &str) -> ShownCell {
    let td = page
        .select(&sel(&format!(r#"td[data-src="{src}"][data-dst="{dst}"]"#)))
        .next()
        .unwrap_or_else(|| panic!("no HTML cell {src}->{dst}"));
    let text_of = |css: &str| {
        td.select(&sel(css))
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
    };
    ShownCell {
        state_attr: td.value().attr("data-state").unwrap().to_string(),
        label: text_of(".state").expect("cell has a state label"),
        p50: text_of(".p50"),
    }
}

#[tokio::test]
async fn the_html_matrix_shows_every_cell_the_json_reports() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra", "sjc"], ManualClock::at(shown_from(w))).await;
    mesh.transport.serve(
        "ams",
        export_stream(
            &[window(
                "ams",
                w,
                vec![answered("fra", &[10.0, 20.0, 20.0]), unanswered("sjc", 60)],
            )],
            "a1",
        ),
    );
    mesh.transport.serve(
        "fra",
        export_stream(&[window("fra", w, vec![answered("ams", &[150.0])])], "f1"),
    );
    mesh.collect().await;

    let json = mesh.matrix().await;
    let (html, content_type) = mesh.get_text("/").await;
    assert!(content_type.starts_with("text/html"), "{content_type}");
    let page = Html::parse_document(&html);

    let probes = json["probes"].as_array().unwrap();
    assert_eq!(probes.len(), 3);
    for src in probes {
        for dst in probes {
            let (src, dst) = (src.as_str().unwrap(), dst.as_str().unwrap());
            let want = cell(&json, src, dst);
            let got = shown(&page, src, dst);
            assert_eq!(
                got.state_attr,
                want["state"].as_str().unwrap(),
                "{src}->{dst}"
            );
            // The state is spelled out, not only coloured.
            let label = match (want["state"].as_str().unwrap(), want["level"].as_str()) {
                ("stale", _) => "Stale",
                ("healthy", _) => "Healthy",
                ("degraded", Some("yellow")) => "Degraded (yellow)",
                ("degraded", Some("red")) => "Degraded (red)",
                ("unreachable", _) => "Unreachable",
                ("no_data", _) => "No data",
                other => panic!("unexpected state {other:?}"),
            };
            assert_eq!(got.label, label, "{src}->{dst}");
            match want["p50_ms"].as_f64() {
                Some(ms) => {
                    let shown: f64 = got
                        .p50
                        .unwrap_or_else(|| panic!("{src}->{dst} shows no p50"))
                        .trim_end_matches("ms")
                        .trim()
                        .parse()
                        .unwrap();
                    assert!((shown - ms).abs() <= 0.05, "{src}->{dst}: {shown} vs {ms}");
                }
                None => assert_eq!(got.p50, None, "{src}->{dst}"),
            }
        }
    }
    // Rows are sources and columns are destinations, in display order.
    let heads: Vec<String> = page
        .select(&sel("thead th[data-dst]"))
        .map(|e| e.value().attr("data-dst").unwrap().to_string())
        .collect();
    assert_eq!(heads, ["ams", "fra", "sjc"]);
    let rows: Vec<String> = page
        .select(&sel("tbody th[data-src]"))
        .map(|e| e.value().attr("data-src").unwrap().to_string())
        .collect();
    assert_eq!(rows, ["ams", "fra", "sjc"]);
}

/// The value of a CSS custom property declared in the page's `:root` rule.
fn root_var(html: &str, name: &str) -> String {
    let root = html.split(":root{").nth(1).expect("page has a :root rule");
    let root = root.split('}').next().unwrap();
    let decl = format!("{name}:");
    let rest = root
        .split(&decl)
        .nth(1)
        .unwrap_or_else(|| panic!("--{name} not declared in :root"));
    rest.split([';', '}']).next().unwrap().trim().to_string()
}

#[tokio::test]
async fn the_page_uses_the_vultr_theme_with_a_text_wordmark_by_default() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let (html, _) = mesh.get_text("/").await;
    let page = Html::parse_document(&html);

    // White text on dark blue, Vultr blue for accents, all from variables.
    assert_eq!(root_var(&html, "--bg"), "#0b1d45");
    assert_eq!(root_var(&html, "--ink"), "#ffffff");
    assert_eq!(root_var(&html, "--brand"), "#007bfc");
    let body_css = html
        .split("body{")
        .nth(1)
        .unwrap()
        .split('}')
        .next()
        .unwrap();
    assert!(body_css.contains("background:var(--bg)") && body_css.contains("color:var(--ink)"));

    // The VULTR wordmark is real text, in capitals, next to "Pingmesh".
    let header: String = page
        .select(&sel("header .brand"))
        .next()
        .unwrap()
        .text()
        .collect();
    assert!(
        header.contains("VULTR") && header.contains("Pingmesh"),
        "{header}"
    );
    assert!(page.select(&sel("header img")).next().is_none());

    // Nothing is fetched from elsewhere.
    for attr in ["src", "href"] {
        for el in page.select(&sel(&format!("[{attr}]"))) {
            let v = el.value().attr(attr).unwrap();
            assert!(
                v.starts_with('/') || v.starts_with('#'),
                "external {attr}: {v}"
            );
        }
    }
    assert!(!html.contains("@import") && !html.contains("url(http"));
}

#[tokio::test]
async fn a_configured_logo_replaces_the_text_wordmark_and_is_served() {
    let dir = std::env::temp_dir().join(format!("pingmesh-logo-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let logo = dir.join("vultr-logo.svg");
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10" fill="#007bfc"/></svg>"##;
    std::fs::write(&logo, svg).unwrap();

    let w = recent_window_start();
    let web = pingmesh_controller::config::WebConfig {
        logo_path: Some(logo),
    };
    let mesh =
        TestController::start_web(&["ams", "fra"], ManualClock::at(shown_from(w)), web).await;
    let (html, _) = mesh.get_text("/").await;
    let page = Html::parse_document(&html);

    let img = page
        .select(&sel("header .brand img"))
        .next()
        .expect("header shows the logo image");
    assert_eq!(img.value().attr("alt"), Some("VULTR"));
    assert!(page.select(&sel("header .wm")).next().is_none());

    let (served, content_type) = mesh.get_text(img.value().attr("src").unwrap()).await;
    assert_eq!(served, svg);
    assert_eq!(content_type, "image/svg+xml");
}

#[tokio::test]
async fn the_mesh_and_protocol_switch_are_links_that_pick_the_matrix() {
    use pingmesh_export::{Family, Protocol};
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    let v6_icmp = unanswered("fra", 60).with(Family::Ipv6, Protocol::Icmp);
    mesh.transport.serve(
        "ams",
        export_stream(
            &[window("ams", w, vec![answered("fra", &[20.0]), v6_icmp])],
            "a1",
        ),
    );
    mesh.collect().await;

    let (html, _) = mesh.get_text("/").await;
    let page = Html::parse_document(&html);
    assert_eq!(shown(&page, "ams", "fra").state_attr, "healthy");
    let current: Vec<String> = page
        .select(&sel(r#"[aria-current="page"]"#))
        .map(|e| e.text().collect())
        .collect();
    assert_eq!(current, ["Matrix", "IPv4", "TCP"]);

    // Follow the IPv6 link, then the ICMP link from there.
    let href = |page: &Html, text: &str| {
        page.select(&sel("nav.seg a"))
            .find(|a| a.text().collect::<String>() == text)
            .unwrap()
            .value()
            .attr("href")
            .unwrap()
            .to_string()
    };
    let (html, _) = mesh.get_text(&href(&page, "IPv6")).await;
    let page = Html::parse_document(&html);
    assert_eq!(shown(&page, "ams", "fra").state_attr, "no_data");
    let (html, _) = mesh.get_text(&href(&page, "ICMP")).await;
    let page = Html::parse_document(&html);
    assert_eq!(shown(&page, "ams", "fra").state_attr, "unreachable");
    let current: Vec<String> = page
        .select(&sel(r#"[aria-current="page"]"#))
        .map(|e| e.text().collect())
        .collect();
    assert_eq!(current, ["Matrix", "IPv6", "ICMP"]);
}

#[tokio::test]
async fn probe_names_are_escaped() {
    let w = recent_window_start();
    let evil = r#"<img src=x onerror=alert(1)>"#;
    let mesh = TestController::start(&[evil, "fra"], ManualClock::at(shown_from(w))).await;
    let (html, _) = mesh.get_text("/").await;
    assert!(!html.contains(evil), "unescaped Metro in page");
    let page = Html::parse_document(&html);
    assert!(page.select(&sel("img")).next().is_none());
    let head = page.select(&sel("thead th[data-dst]")).next().unwrap();
    assert_eq!(head.text().collect::<String>(), evil);
}

#[tokio::test]
async fn every_html_page_carries_the_version_and_commit_banner() {
    let w = recent_window_start();
    let mesh = TestController::start(&["ams", "fra"], ManualClock::at(shown_from(w))).await;
    mesh.transport.serve(
        "ams",
        export_stream(&[window("ams", w, vec![answered("fra", &[20.0])])], "a1"),
    );
    mesh.transport.serve(
        "fra",
        export_stream(&[window("fra", w, vec![answered("ams", &[20.0])])], "f1"),
    );
    mesh.collect().await;

    let pages = [
        "/",
        "/probes",
        "/map",
        "/triage",
        "/triage?range=24h",
        "/pair?src=ams&dst=fra",
    ];
    for path in pages {
        let (html, content_type) = mesh.get_text(path).await;
        assert!(
            content_type.starts_with("text/html"),
            "{path}: {content_type}"
        );
        let page = Html::parse_document(&html);
        let banner = page
            .select(&sel("footer.version-banner#version-banner"))
            .next()
            .unwrap_or_else(|| panic!("{path}: no version banner"));
        assert_eq!(
            banner.value().attr("data-version"),
            Some(pingmesh_buildinfo::VERSION),
            "{path}"
        );
        assert_eq!(
            banner.value().attr("data-commit"),
            Some(pingmesh_buildinfo::COMMIT),
            "{path}"
        );
        let text = banner.text().collect::<String>();
        assert!(
            text.contains("Pingmesh") && text.contains(pingmesh_buildinfo::VERSION),
            "{path}: {text}"
        );
        assert!(
            text.contains(&pingmesh_buildinfo::current_short_commit()),
            "{path}: {text}"
        );
        assert_eq!(
            page.select(&sel("footer.version-banner")).count(),
            1,
            "{path}: one banner"
        );
        // It is the last thing in the document, fixed at the bottom of the screen by the theme.
        assert!(
            html.contains("</main><footer class=\"version-banner\""),
            "{path}"
        );
        assert!(html.contains(".version-banner{position:fixed"), "{path}");
    }

    // Refused web forms render an HTML error page in the shared theme too.
    let (status, _, html) = mesh.post_form("/silence", "metro=ams&reason=test").await;
    assert_eq!(status, 403, "{html}");
    let page = Html::parse_document(&html);
    let banner = page
        .select(&sel("footer.version-banner#version-banner"))
        .next()
        .expect("silence error page has no version banner");
    assert_eq!(
        banner.value().attr("data-version"),
        Some(pingmesh_buildinfo::VERSION)
    );
    assert_eq!(
        banner.value().attr("data-commit"),
        Some(pingmesh_buildinfo::COMMIT)
    );
}
