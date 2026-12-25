//! Hostile and expensive inputs, one child process per case.
//!
//! Run a subset by name: `cargo test -p litehtml --all-features --test hostile -- table`.
//! `HOSTILE_NO_LIMIT=1` is for AddressSanitizer: no memory cap, no time limits.
//! `HOSTILE_CASE=<name> <test binary>` runs one case in the current process, for a debugger.

use std::cell::{Cell, RefCell};
use std::io::Read;
use std::process::{Command, ExitCode, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::{env, thread};

use litehtml::html::{prepare_html, sanitize_html};
use litehtml::pixbuf::{render_to_rgba, PixbufContainer};
use litehtml::selection::Selection;
use litehtml::{
    Color, Document, DocumentContainer, DrawContext, Element, FontDescription, FontHandle,
    FontMetrics, MediaFeatures, Position,
};

/// On Linux a child gets 60 s of CPU time. Alone, a case needs up to 15 s, but more next to other cases.
const DEADLINE: Duration = Duration::from_secs(if cfg!(target_os = "linux") { 120 } else { 60 });
const STDERR_LINES: usize = 40;

/// A case passes if its function returns without panicking.
const CASES: &[(&str, fn())] = &[
    ("deep-div", || renders(&nested("<div>", 100_000))),
    ("deep-span", || renders(&nested("<span>", 100_000))),
    ("deep-table", || renders(&nested("<table><tr><td>", 20))),
    ("deep-flex", || {
        renders(&nested("<div style='display:flex'>", 20))
    }),
    // One element per level with the largest stack frames.
    ("deep-flex-512", || {
        renders(&nested("<div style='display:flex'>", 512))
    }),
    ("deep-cell-512", || {
        renders(&nested("<div style='display:table-cell'>", 512))
    }),
    ("deep-reopened", deep_reopened),
    ("deep-fragment", deep_fragment),
    ("deep-words", || {
        let words = "word ".repeat(300);
        renders(&format!("{}{words}", "<table><tr><td>".repeat(20)))
    }),
    ("deep-grid", || {
        let cells = "<td colspan=100>".repeat(1_000);
        renders(&format!(
            "{}<table><tr>{cells}",
            "<table><tr><td>".repeat(12)
        ))
    }),
    ("budget-blank", || {
        budget_blank("<table><tr><td>", "</table>")
    }),
    ("budget-blank-inline", || {
        budget_blank("<span style='display:inline-flex'>", "</span>")
    }),
    ("budget-refilled", budget_refilled),
    ("grid", || renders(&grid(15))),
    ("words", || {
        renders(&format!("<p>{}</p>", "lorem ipsum ".repeat(100)))
    }),
    ("words-distinct", || {
        let han = ('\u{4e00}'..'\u{7000}').collect::<String>();
        renders(&format!("<p>{han}"))
    }),
    ("words-distinct-600", || {
        let han = ('\u{4e00}'..'\u{7000}').collect::<String>();
        renders(&format!("<p style='font:600 16px sans-serif'>{han}"))
    }),
    ("words-distinct-bold", || {
        let han = ('\u{4e00}'..'\u{7000}').collect::<String>();
        renders(&format!("<b>{han}"))
    }),
    ("words-no-font", || {
        let words = ('\u{100000}'..'\u{102000}').map(|c| format!("a{c} "));
        renders(&words.collect::<String>())
    }),
    ("words-symbol", || {
        // Hardly any font has these, and they belong to no script.
        let words = (0..1_000).map(|n| format!("a{n}\u{1d2c0} b{n}\u{1cd00} "));
        renders(&words.collect::<String>())
    }),
    ("gradient", || {
        paints_after("<div style='height:50px;background:linear-gradient(red,blue)'>x</div>")
    }),
    ("clip", || {
        paints_after(&"<div style='overflow:hidden;height:5px'>x</div>".repeat(20))
    }),
    ("clip-tall", clip_tall),
    ("huge-font", || {
        for size in ["1e5px", "1e9px", "1e39px", "60000px", "99999em", "1e30%"] {
            renders(&format!("<p style='font-size:{size}'>x"));
        }
        renders("<p style='font-size:60000px'>WMQ@");
        renders(&format!(
            "<nobr style='font-size:60000px'>{}",
            "W".repeat(5_000)
        ));
    }),
    ("no-font-size", || {
        for size in ["0", "-1px", "0.4px", "-1e39px", "1e-39px"] {
            paints_after(&format!(
                "<div style='font-size:{size}'><u>x</u><ol><li>y</ol></div>"
            ));
        }
    }),
    // Every weight and every size asks for a font.
    ("font-weights", || {
        let words = (1..1000).map(|n| format!("<i style='font-weight:{n}'>x</i> "));
        renders(&words.collect::<String>())
    }),
    ("font-families", || {
        let names = "missing,".repeat(20_000);
        let words = (1..500).map(|n| format!("<i style='font-size:{n}px'>x</i> "));
        let words = words.collect::<String>();
        renders(&format!("<div style='font-family:{names}serif'>{words}"))
    }),
    ("decoration-size", || {
        for value in ["1e9px", "1e39px", "0.00001px", "1e30%", "99999em"] {
            renders(&format!("<u style='text-decoration-thickness:{value}'>x"));
        }
    }),
    ("prepare-unclosed", || {
        // Quadratic scanning misses the deadline.
        for unit in [
            "<!--",
            "<!-- -->",
            "<a ",
            "<a b=\"",
            "<",
            "</",
            "&",
            "<iframe>",
            "<title>",
            "<form>",
            "<button></form>",
            "<script>",
            "<script><!--",
            "<svg><style><!--",
            "<svg><style>",
            "<link rel=",
        ] {
            prepare_html(unit.repeat(200_000).as_bytes(), None, None);
        }
    }),
    ("prepare-src", || {
        let prepared = prepare_html("src=data:,".repeat(10_000).as_bytes(), None, None);
        assert!(prepared.images.is_empty());
        let html = format!("<img src=\"data:,{}\">", "x".repeat(1000)).repeat(2_000);
        assert_eq!(prepare_html(html.as_bytes(), None, None).images.len(), 1);
    }),
    ("sanitize-script", || {
        assert_eq!(sanitize_html("<script>x</script><p>y</p>"), "<p>y</p>")
    }),
    ("import-loop", import_loop),
    ("iso-2022-jp", || {
        renders("<meta charset=\"iso-2022-jp\">\u{1b}$Zx")
    }),
    ("gif-0x0", || {
        let gif =
            b"GIF89a\0\0\0\0\x80\0\0\xff\xff\xff\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
        PixbufContainer::new(10, 10).load_image_data("x", gif);
    }),
    ("media-list", || {
        let css = format!(
            "@media {}a{{{}}}",
            "a,".repeat(50_000),
            "b{}".repeat(50_000)
        );
        let mut container = PixbufContainer::new(10, 10);
        let mut doc = Document::from_html("x", &mut container, None, None).unwrap();
        doc.add_stylesheet(&css, None, None).unwrap();
    }),
    ("rowspan-negative", || {
        renders("<table><tr><td rowspan=2>a<td rowspan=-100000000>b<tr><td>c</table>")
    }),
    ("rowspan-minus-3", || {
        renders("<table><tr><td rowspan=2>a<td rowspan=-3>b<tr><td>c</table>")
    }),
    ("rowspan-fill", || {
        renders(&format!(
            "<table>{}</table>",
            "<tr><td rowspan=65534>".repeat(2_000)
        ))
    }),
    ("rowspan-columns", || {
        let first = "<td rowspan=65534>".repeat(9);
        let rows = "<tr><td>".repeat(30_000);
        renders(&format!("<table><tr>{first}{rows}</table>"))
    }),
    ("colspan-negative", || {
        renders("<table><tr><td colspan=-100000000>a</table>")
    }),
    ("colspan-0", || {
        renders("<table><tr><td colspan=0>a</table>")
    }),
    ("colspan-huge", || {
        renders("<table><tr><td colspan=100000000>a</table>")
    }),
    ("grid-huge", || {
        let columns = "<td>".repeat(5_000);
        let rows = "<tr><td>".repeat(5_000);
        renders(&format!("<table><tr>{columns}{rows}</table>"))
    }),
    ("grid-many", || {
        let table = format!(
            "<table><tr><td colspan=1000>x{}</table>",
            "<tr>".repeat(999)
        );
        paints_after(&format!(
            "<div style='height:50px;overflow:hidden'>{}</div>",
            table.repeat(80)
        ))
    }),
    ("grid-nested", || {
        let rows = "<tr>".repeat(999);
        renders(&format!("<table><tr><td colspan=1000>{rows}<tr><td>").repeat(4))
    }),
    ("grid-rebuilt", grid_rebuilt),
    ("root-bolder", || {
        renders("<html style='font-weight:bolder'>x");
        renders("<html style='font-weight:lighter'>x");
    }),
    ("br-before-float", || {
        renders("<div style='width:200px'><br clear=all>aaaaaaaaaaaaaa<span style='float:left;width:150px'>f</span></div>")
    }),
    ("gradient-equal-percent", || {
        paints_after("<div style='height:50px;background:repeating-linear-gradient(red 50%,blue 50%)'>x</div>")
    }),
    ("gradient-equal-px", || {
        paints_after("<div style='height:50px;background:repeating-linear-gradient(red 10px,blue 10px)'>x</div>")
    }),
    ("gradient-reversed", || {
        paints_after("<div style='height:50px;background:repeating-linear-gradient(red 20px,blue 10px)'>x</div>")
    }),
    ("gradient-tiny-period", || {
        paints_after("<div style='height:50px;background:repeating-linear-gradient(red 25px,blue 25.00001px)'>x</div>")
    }),
    ("gradient-many-points", || {
        paints_after("<div style='width:200px;height:100px;background:repeating-linear-gradient(red 0,blue 0.0201px)'>x</div>")
    }),
    ("gradient-boxes", || {
        for gradient in ["linear", "radial"] {
            let style = format!(
                "p{{position:absolute;margin:0;width:400px;height:100px;\
                 background:repeating-{gradient}-gradient(red,blue .02%)}}"
            );
            paints_after(&format!("<style>{style}</style>{}", "<p></p>".repeat(20)));
        }
    }),
    ("image-tiles", image_tiles),
    ("flex-margin-huge", || {
        renders("<div style='display:flex;width:100000000px'><div style='margin-left:auto'>x</div></div>")
    }),
    ("flex-stretch-huge", || {
        let items = "<div style='width:100%'>x</div>".repeat(3);
        renders(&format!(
            "<div style='display:flex;flex-wrap:wrap;height:1e15px'>{items}</div>"
        ))
    }),
    ("table-percent-huge", || {
        renders("<table style='width:100000000px'><tr><td style='width:50%'><div style='width:90000000px'>a</div><td style='width:50%'>b</table>")
    }),
    ("roman", || {
        for case in ["lower", "upper"] {
            renders(&format!(
                "<ol style='list-style-type:{case}-roman' start=2000000000><li>x</ol>"
            ));
        }
    }),
    ("parse-errors", || {
        renders(&format!(
            "{}{}",
            nested("<div>", 200),
            "</x>".repeat(2_600_000)
        ))
    }),
    ("duplicate-attribute", || {
        assert!(has_attribute("<p x x y>", "y"))
    }),
    ("attributes", || {
        // The `<html>` tags after the first add their attributes to it.
        for tag in ["<p", "<html"] {
            let tags: String = (0..100_000)
                .map(|i| match i % 900 {
                    0 if tag == "<html" => format!("><html a{i}=1"),
                    _ => format!(" a{i}=1"),
                })
                .collect();
            let html = format!("{tag}{tags}>x");
            assert!(has_attribute(&html, "a999"));
            assert!(!has_attribute(&html, "a1000"));
        }
    }),
    ("reopened", || {
        let html = format!("{}{}", unclosed_bold(490, ""), "<p>x".repeat(8_000));
        renders(&html);
        assert!(matches("p ~ p b", &html));
        assert!(peak_memory_mb() < 1_500, "{} MB", peak_memory_mb());
    }),
    ("reopened-attributes", || {
        let long = format!("a={}", "x".repeat(100_000));
        let many: String = (0..900).map(|i| format!("a{i} ")).collect();
        for attributes in [long, many] {
            let html = format!("{}{}", unclosed_bold(3, &attributes), "<p>x".repeat(20_000));
            renders(&html);
        }
        assert!(peak_memory_mb() < 1_500, "{} MB", peak_memory_mb());
    }),
    ("float-infinite", || {
        let float = |css: &str| format!("<p style='float:{css}'>a</p>");
        for (first, second) in [("left", "left"), ("right", "right"), ("left", "right")] {
            for margin in [
                "1e39px 0",
                "-1e39px 0 1e39px",
                "0 1e39px",
                "1e8px 0",
                "0e999px",
            ] {
                let first = float(&format!("{first};margin:{margin}"));
                let second = float(&format!("{second};width:400px"));
                lays_out(&format!("{first}{second}"));
                lays_out(&format!("<div style='width:9px'>{first}</div>{second}a"));
            }
        }
    }),
    ("number-range", number_range),
    ("inline-clip", inline_clip),
    ("css-parens", || {
        renders(&format!("<style>a{}</style><p>x", "(".repeat(100_000)))
    }),
    ("css-not", || {
        let not = format!("{}a{}", ":not(".repeat(20_000), ")".repeat(20_000));
        renders(&format!("<style>{not}{{color:red}}</style><p>x"));
    }),
    ("css-chain", || {
        renders(&format!(
            "<style>{}{{color:red}}</style><a>x",
            " a".repeat(100_000)
        ))
    }),
    ("css-chain-not", || {
        // The leftmost compound of every chain holds the next one.
        let chain = format!(":not({}", "a ".repeat(400)).repeat(90);
        renders(&format!(
            "<style>{chain}{}{{color:red}}</style><a>x",
            ")".repeat(90)
        ))
    }),
    ("css-media", || {
        let open = "@media all{".repeat(50_000);
        renders(&format!("<style>{open}p{{color:red}}</style><p>x"))
    }),
    ("css-media-parens", || {
        let query = format!("{}color{}", "(".repeat(50_000), ")".repeat(50_000));
        renders(&format!(
            "<style>@media {query}{{p{{color:red}}}}</style><p>x"
        ))
    }),
    ("css-nested-limit", || {
        // One level below the limit, so every token is moved up through all levels.
        let value = format!("{}{}", "(".repeat(99), "x ".repeat(100_000));
        renders(&format!("<style>p{{color:{value}}}</style><p>x"))
    }),
    ("select-descendant", || {
        let divs = nested("<div>", 50);
        assert!(!matches(&format!("x{}", " div".repeat(25)), &divs));
        assert!(matches(&format!("body{}", " div".repeat(25)), &divs));
        assert!(matches("body div:not(p div)>div", &divs));
    }),
    ("select-sibling", || {
        let divs = "<div>x</div>".repeat(50);
        assert!(!matches(&format!("x{}", "~div".repeat(25)), &divs));
        assert!(matches(&format!("div{}", "~div".repeat(25)), &divs));
    }),
    ("select-mixed", || {
        let divs = "<div>".repeat(512);
        for unit in [" div>div", " div:not(p div)>div", "~b+div>div"] {
            assert!(!matches(&format!("x{}", unit.repeat(33)), &divs));
        }
        assert!(matches(&format!("body{}", " div>div".repeat(49)), &divs));
        // The first <b> has no sibling to its left, and no <x> above it.
        let siblings = "<b></b><a></a><b></b><i></i>";
        assert!(matches("a+b:not(x b)~i", siblings));
    }),
    ("select-list", || {
        let list = ["x p"; 4_000].join(",");
        let selector = format!("p:last-child:nth-child(n of {list})");
        assert!(!matches(&selector, &"<p></p>".repeat(4_000)));
        assert!(peak_memory_mb() < 500, "{} MB", peak_memory_mb());
    }),
    ("select-nth", || {
        let paragraphs = "<p>x</p>".repeat(40);
        let nth = |innermost: &str| {
            (0..12).fold(innermost.to_string(), |s, _| {
                format!(":nth-child(n of {s})")
            })
        };
        assert!(matches(&nth("p"), &paragraphs));
        assert!(!matches(&nth("x"), &paragraphs));
    }),
    ("select-position", || {
        let html = "<p><a></a>x <b></b>x <i></i>";
        for selector in [
            "a:nth-child(1)",
            "b:nth-child(2)",
            "b:nth-child(-n+2)",
            "b:nth-last-child(2)",
            "a:nth-last-child(n+3)",
            "i:last-child",
            "a+b+i",
            "a~i",
        ] {
            assert!(matches(selector, html), "{selector}");
        }
        for selector in [
            "i:nth-child(2)",
            "i:nth-child(-n+2)",
            "a:nth-child(-n)",
            "a:nth-last-child(2)",
            "b:last-child",
            "a+i",
            "b+a",
            "i~a",
        ] {
            assert!(!matches(selector, html), "{selector}");
        }
    }),
    ("select-tag-list", || selects("x,", PARAGRAPH)),
    ("select-ancestor-list", || selects("x p,", PARAGRAPH)),
    ("select-attribute-list", || selects("p[x],", PARAGRAPH)),
    ("select-not-list", || selects(":not(x p) i p,", PARAGRAPH)),
    ("select-nth-2", || selects("p:nth-child(2)", PARAGRAPH)),
    ("select-nth-odd", || selects("p:nth-child(2n+1)", PARAGRAPH)),
    ("select-nth-last-odd", || {
        selects("p:nth-last-child(2n+1)", PARAGRAPH)
    }),
    ("select-adjacent", || selects("a+p", PARAGRAPH)),
    ("select-general", || selects("a~p", PARAGRAPH)),
    ("select-value", || {
        selects("p[x~=a],", &format!("<p x='{}'>", "b ".repeat(250_000)))
    }),
    ("select-value-overlap", || {
        let value = "a".repeat(500_000);
        selects("p[x*=aaaaaaaaab],", &format!("<p x='{value}'>"))
    }),
    ("select-classes", || {
        let classes: String = (0..70_000).map(|i| format!("a{i} ")).collect();
        selects("p.x,", &format!("<p class='{classes}'>"))
    }),
    ("select-counter", || {
        styles("p{counter-increment:a}", &PARAGRAPH.repeat(160_000));
        styles("p::before{content:counter(a)}", &PARAGRAPH.repeat(160_000));
    }),
    ("select-counters", || {
        let content = "counters(a,'')".repeat(30);
        let rules = format!("b::before{{content:{content}}}").repeat(1_000);
        let html = nested("<div>", 500) + &"<b></b>".repeat(10_000);
        styles(&rules, &html);
    }),
    ("select-counter-names", || {
        let names: String = (0..35_000).map(|i| format!("a{i} ")).collect();
        let rules = "p{color:red}".repeat(20_000);
        for property in ["increment", "reset"] {
            let css = format!("p{{counter-{property}:{names}}}{rules}");
            styles(&css, &PARAGRAPH.repeat(100));
        }
    }),
    ("select-counter-value", || {
        let html = "<ol><li>x</li><li><p>x</p></li><li>x</li></ol><b>x</b>";
        let css = "ol{counter-reset:a 3}li{counter-increment:a 2}li::before{content:counter(a)}\
                   p{counter-reset:a}p::before{content:counters(a,'.')}b::before{content:counter(b)}";
        let mut container = ImportLoop::default();
        let html = format!("<style>{css}</style>{html}");
        let doc = Document::from_html(&html, &mut container, None, None).unwrap();
        assert_eq!(doc.root().unwrap().get_text(), "5x77.0x9x0x");
    }),
    ("select-content-none", || {
        let rules = "body::before{content:'x'}body::before{content:none}";
        styles(&rules.repeat(20_000), &PARAGRAPH.repeat(160_000));
    }),
    ("select-content", || {
        let rule = format!("p::before{{content:'{}'}}", "x ".repeat(50));
        styles(&rule.repeat(4_000), &PARAGRAPH.repeat(160_000));
    }),
    ("select-gave-up", || {
        // `:not()` must not turn a selector that ran out of steps into a match.
        let html = PARAGRAPH.repeat(100_000) + "</p><i>";
        assert!(!matches(
            "i:not(:nth-child(n+3 of :nth-child(n of *)))",
            &html
        ));
    }),
    ("select-restyle", select_restyle),
    ("select-fragment", select_fragment),
    ("generated-pseudo-class", || {
        for class in [
            "first-child",
            "last-child",
            "only-of-type",
            "nth-child(n)",
            "nth-last-child(1)",
            "not(p)",
            "is(:first-child)",
        ] {
            generated(&format!(":{class}::before"), "'x'");
            generated(&format!(":{class}::after"), "'x'");
        }
    }),
    ("generated-twice", || generated("*::before::after", "'x'")),
    ("generated-image", || {
        generated("img::before", "url(a)");
        generated(":first-child::after", "url(a)");
    }),
    ("generated-user-style", || {
        let mut container = ImportLoop::default();
        let user = Some(":first-child::after{content:'x'}");
        let mut doc = Document::from_html("<p>", &mut container, None, user).unwrap();
        append(&mut doc, "p", "<b></b>", false);
        assert_eq!(doc.root().unwrap().get_text(), "xxx");
    }),
    ("generated-not-counted", || {
        let mut container = ImportLoop::default();
        let html = "<style>div::before,div::after{content:'x'}p{font-size:9px}\
                    p:first-child:last-child:only-child:nth-child(1){font-size:50px}</style><div><p>";
        let doc = Document::from_html(html, &mut container, None, None).unwrap();
        assert_eq!(font_size(&doc, "p"), 50.0);
    }),
    ("list-long", || {
        renders(&format!("<ol>{}</ol>", "<li>".repeat(125_000)))
    }),
    ("list-numbers", list_numbers),
    ("table-parts-mixed", || {
        for part in ["table-cell", "table-row", "table-row-group"] {
            let style = format!("<style>b{{display:{part}}}</style>");
            renders(&(style + &"<b></b><i></i>x".repeat(33_000)));
        }
    }),
    ("append-after-table", || {
        let mut container = PixbufContainer::new(400, 300);
        let html = "<p></p><b><div style='display:inline-table'><i style='display:block'></i>\
                    <div style='display:table-row'><div></div></div></div></b>";
        let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
        append(&mut doc, "p", "x", false);
        let _ = doc.render(400.0);
    }),
    ("floats", floats),
    ("layers", || {
        // Hit tests and drawing go through all elements once per z-index.
        let layers =
            (0..40_000).map(|z| format!("<p style='position:relative;height:9px;z-index:{z}'>x"));
        let pane = "<div style='overflow:auto;height:50px'>";
        let html = pane.to_string() + &layers.collect::<String>();
        let mut container = ImportLoop::default();
        let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
        let _ = doc.render(400.0);
        assert_eq!(doc.on_scroll(0.0, 9.0, 9.0, 9.0, 9.0, 9.0).y, 9.0);
        doc.on_mouse_over(9.0, 9.0, 9.0, 9.0);
        doc.draw(DrawContext::default(), 0.0, 0.0, None);
    }),
    ("append-flex", append_flex),
    ("var-doubling", || {
        let vars = doubling_vars(30);
        renders(&format!(
            "<style>:root{{{vars}}}p{{font-family:var(--a29)}}</style><p>x"
        ))
    }),
    ("var-every-element", || {
        renders(&format!(
            "<style>*{{{}}}</style>{}",
            doubling_vars(16),
            "<p>x".repeat(1_000)
        ));
    }),
    ("var-text", || {
        // Few tokens, but each of them is long.
        let text = "x".repeat(300);
        let vars = doubling_vars(14);
        // The first is over the limit for one declaration.
        for (last, count, peak) in [(13, 150, 700), (10, 5_000, 2_500)] {
            lays_out(&format!(
                "<style>:root{{{vars}--a0:'{text}'}}*{{--b:var(--a{last})}}</style>{}",
                "<p>x".repeat(count)
            ));
            assert!(peak_memory_mb() < peak, "{} MB", peak_memory_mb());
        }
    }),
    ("restyle-hover", || {
        restyle(|doc, _, i| {
            doc.on_mouse_over(5.0, 5.0 + 100.0 * (i % 2) as f32, 0.0, 0.0);
        })
    }),
    ("restyle-media", || {
        restyle(|doc, width, i| {
            width.set(200.0 * ((i + 1) % 2) as f32);
            assert!(doc.media_changed());
        })
    }),
    ("restyle-stylesheet", || {
        restyle(|doc, _, _| {
            let css = "p{--b1:var(--a14);font-size:var(--size)}";
            doc.add_stylesheet(css, None, None).unwrap();
        })
    }),
    ("restyle-replace", || {
        restyle(|doc, _, _| append(doc, "div", "<p a>x", true))
    }),
    ("restyle-replace-table", || {
        restyle(|doc, _, _| append(doc, "div", "<table><tr><td><p a>x</table>", true));
        // Without a table around it, the cell gets one that no element contains.
        restyle(|doc, _, _| {
            let cell = "<div style='display:table-cell'><p a>x</div>";
            append(doc, "div", cell, true)
        });
    }),
    ("restyle-held", restyle_held),
    ("grid-replaced", grid_replaced),
    ("replace-hidden", || {
        let mut container = ImportLoop::default();
        let html = "<div style='display:none'>x</div>";
        let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
        append(&mut doc, "div", "<p>y", true);
        assert_eq!(doc.root().unwrap().get_text(), "y");
    }),
    ("flex-factors", || {
        for (factor, count) in [(1e6, 3), (3e6, 1), (1e30, 3)] {
            let mut container = ImportLoop::default();
            let item = format!("<p style='flex:{factor} {factor} 0'>x</p>");
            let html = format!("<div style='display:flex'>{}</div>", item.repeat(count));
            let html = format!("<body style='margin:0'>{html}");
            let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
            let _ = doc.render(300.0);
            let width = doc
                .root()
                .unwrap()
                .select_one("p")
                .unwrap()
                .placement()
                .width;
            let expected = 300.0 / count as f32;
            assert!((width - expected).abs() < 1.0, "{factor}: {width}");
        }
    }),
    ("content-counters", || {
        let text = "x".repeat(20_000);
        lays_out(&format!(
            "<style>div{{counter-reset:a}}div::before{{content:counters(a,'{text}')}}</style>{}",
            nested("<div>", 500)
        ));
        assert!(peak_memory_mb() < 500, "{} MB", peak_memory_mb());
    }),
    ("content-counter", || {
        let css = format!("div::after{{content:{}}}", "counter(a)".repeat(50_000));
        let html = format!("<div>{}</div>", "a ".repeat(250_000));
        // After the content, no units are left for another rule.
        styles(
            &format!("div:hover{{color:red}}div{{padding:9px}}{css}"),
            &html,
        );
    }),
    ("content-attr", || {
        for value in ["x".repeat(70_000), "x ".repeat(7_000)] {
            let content = "attr(a)".repeat(10_000);
            lays_out(&format!(
                "<style>p::before{{content:{content}}}</style><p a='{value}'>x"
            ));
        }
        assert!(peak_memory_mb() < 2_500, "{} MB", peak_memory_mb());
    }),
    ("content-string", || {
        content_on_every_element(&format!("'{}'", "x ".repeat(5_000)))
    }),
    ("content-images", || {
        content_on_every_element(&"url(a)".repeat(5_000))
    }),
    ("background-layers", || {
        let background = |layers: usize, color: &str| {
            let html = format!(
                "<p style='height:9px;background:{}{color}'>",
                "url(a),".repeat(layers - 1)
            );
            !is_blank(render(&html).pixels())
        };
        assert!(background(1_000, "#010203"));
        assert!(!background(1_001, "#010203"));
        let stops = |stops: usize| {
            background(
                1,
                &format!("linear-gradient({})", vec!["red"; stops].join(",")),
            )
        };
        assert!(stops(1_000));
        assert!(!stops(1_001));
    }),
    ("copied-layers", || {
        copied(
            &format!("background:{}", ["url(a)"; 1_000].join(",")),
            15_000,
        );
        let gradient = format!("linear-gradient({})", ["red"; 1_000].join(","));
        copied(&format!("background:{}", [&*gradient; 30].join(",")), 5_000);
    }),
    ("copied-text", || {
        copied(&format!("font-family:{}", "x".repeat(100_000)), 25_000)
    }),
    ("copied-custom", || {
        let custom: String = (0..10_000).map(|i| format!("--a{i}:;")).collect();
        copied(&custom, 5_000)
    }),
    ("inherited-text", || {
        let text = "x".repeat(100_000);
        for property in ["font-family", "cursor", "list-style-image"] {
            let value = match property {
                "list-style-image" => format!("url({text})"),
                _ => text.clone(),
            };
            let html = "<p>x".repeat(50_000);
            lays_out(&format!("<body style='{property}:{value}'>{html}"));
        }
        assert!(peak_memory_mb() < 2_500, "{} MB", peak_memory_mb());
    }),
    ("matched-rules", || {
        let html = format!(
            "<style>{}</style>{}",
            "p{color:red}".repeat(10_000),
            "<p>x".repeat(12_000)
        );
        lays_out(&html);
        assert!(peak_memory_mb() < 2_500, "{} MB", peak_memory_mb());
    }),
    ("var-nested", || {
        let (open, close) = ("(".repeat(90), ")".repeat(90));
        let vars: String = (1..2_000)
            .map(|i| format!("--a{i}:{open}var(--a{}){close};", i - 1))
            .collect();
        renders(&format!(
            "<style>p{{--a0:x;{vars}color:var(--a1999)}}</style><p>x"
        ))
    }),
    ("var-many", || {
        let vars: String = (0..60_000).map(|i| format!("var(--x{i},a) ")).collect();
        renders(&format!("<style>p{{color:{vars}}}</style><p>x"))
    }),
    ("threads", threads),
    ("selection-dropped", selection_dropped),
    ("selection-hover", selection_hover),
    ("selection-words", selection_words),
];

/// Every sheet imports itself twice, so the imports both nest and fan out.
#[derive(Default)]
struct ImportLoop(Cell<usize>, Rc<Cell<f32>>, Rc<RefCell<String>>);

impl DocumentContainer for ImportLoop {
    fn create_font(&mut self, _: &FontDescription) -> (FontHandle, FontMetrics) {
        (FontHandle(1), FontMetrics::default())
    }
    fn delete_font(&mut self, _: FontHandle) {}
    fn text_width(&self, text: &str, _: FontHandle) -> f32 {
        text.len() as f32
    }
    fn draw_text(&mut self, _: DrawContext, text: &str, _: FontHandle, _: Color, _: Position) {
        if text.ends_with('.') {
            self.2.borrow_mut().push_str(text);
        }
    }
    fn get_viewport(&self) -> Position {
        Position::default()
    }
    fn get_media_features(&self) -> MediaFeatures {
        MediaFeatures {
            width: self.1.get(),
            ..MediaFeatures::default()
        }
    }
    fn import_css(&self, _: &str, _: &str) -> (String, Option<String>) {
        self.0.set(self.0.get() + 1);
        ("@import \"a.css\";@import \"a.css\";".into(), None)
    }
}

fn import_loop() {
    let mut container = ImportLoop::default();
    let html = "<style>@import \"a.css\";</style>x";
    drop(Document::from_html(html, &mut container, None, None).unwrap());
    assert_eq!(container.0.get(), 256);
}

fn has_attribute(html: &str, name: &str) -> bool {
    matches(&format!("[{name}]"), html)
}

fn matches(selector: &str, html: &str) -> bool {
    let mut container = ImportLoop::default();
    let doc = Document::from_html(html, &mut container, None, None).unwrap();
    let root = doc.root().unwrap();
    root.select_one(selector).is_some()
}

const PARAGRAPH: &str = "<p>";

/// The user style still applies after `css`.
fn styles(css: &str, html: &str) {
    let html = format!("<style>{css}</style>{html}<i>x");
    let mut container = ImportLoop::default();
    let user = Some("i{font-size:50px}");
    let mut doc = Document::from_html(&html, &mut container, None, user).unwrap();
    assert_eq!(font_size(&doc, "i"), 50.0);
    if css.contains(":hover") {
        let _ = doc.render(400.0);
        assert!(doc.on_mouse_over(9.0, 9.0, 9.0, 9.0));
    }
}

/// 500 KB of `selector`, if it ends in a comma, on 500 KB of `tag`. The user style still applies,
/// also after a mouse event.
fn selects(selector: &str, tag: &str) {
    let count = |unit: &str| (500_000 / unit.len()).max(1);
    let selectors = match selector.ends_with(',') {
        true => selector.repeat(count(selector)) + "x",
        false => selector.to_string(),
    };
    let html = format!(
        "<style>p:hover,{selectors}{{color:red}}</style>{}<i>x",
        tag.repeat(count(tag))
    );
    let mut container = ImportLoop::default();
    let user = Some("i{font-size:50px}");
    let mut doc = Document::from_html(&html, &mut container, None, user).unwrap();
    assert_eq!(font_size(&doc, "i"), 50.0);
    let _ = doc.render(400.0);
    doc.on_mouse_over(1.0, 1.0, 1.0, 1.0);
    assert_eq!(font_size(&doc, "i"), 50.0);
}

/// Generated elements and the images in them don't get generated elements of their own.
fn generated(selector: &str, content: &str) {
    render(&format!(
        "<style>{selector}{{content:{content}}}{selector}{{color:red}}</style><p></p><img src=a>x"
    ));
}

fn font_size(doc: &Document, selector: &str) -> f32 {
    let root = doc.root().unwrap();
    root.select_one(selector).unwrap().font_size()
}

/// Enough siblings to use up the steps of a mouse event, but not those of a stylesheet.
fn select_restyle() {
    let mut container = ImportLoop::default();
    let width = container.1.clone();
    let html = format!(
        "<style>body,p{{margin:0}}p:nth-child(n){{height:20px}}i{{font-size:40px}}\
         body:hover{{font-size:30px}}@media (max-width:100px){{i{{color:red}}}}</style>\
         {}<i>x</i><b>x",
        "<p>x</p>".repeat(15_000)
    );
    let user = Some("b{font-size:50px}");
    let mut doc = Document::from_html(&html, &mut container, None, user).unwrap();
    let _ = doc.render(400.0);
    let height = doc.height();
    assert!(doc.on_mouse_over(1.0, 20.0, 1.0, 20.0));
    let _ = doc.render(400.0);
    assert_eq!(doc.height(), height);
    assert_eq!(font_size(&doc, "body"), 30.0);
    assert_eq!(font_size(&doc, "i"), 40.0);
    assert_eq!(font_size(&doc, "b"), 50.0);

    width.set(200.0);
    assert!(doc.media_changed());
    assert_eq!(font_size(&doc, "i"), 40.0);
    assert_eq!(font_size(&doc, "b"), 50.0);
}

fn select_fragment() {
    let mut container = ImportLoop::default();
    let html = format!("<style>{}y{{color:red}}</style><div>", "x,".repeat(250_000));
    let user = Some("i{font-size:50px}");
    let mut doc = Document::from_html(&html, &mut container, None, user).unwrap();
    let fragment = format!("{}<h1></h1><i>x", "<p>".repeat(160_000));
    append(&mut doc, "div", &fragment, false);
    assert_eq!(font_size(&doc, "h1"), 32.0);
    assert_eq!(font_size(&doc, "i"), 50.0);

    // The default stylesheet looks at this value for every cell.
    let border = "0".repeat(250_000);
    let table = format!("<table border='{border}'><tr>{}", "<td>".repeat(36_000));
    append(&mut doc, "div", &format!("{table}</table><i>x"), true);
    assert_eq!(font_size(&doc, "i"), 50.0);
}

fn list_numbers() {
    let mut container = ImportLoop::default();
    let markers = container.2.clone();
    let html = "<ol start=3><li>x<li>x<ol><li>x<li>x</ol><p>x</p><li style='display:none'>x\
                <li style='list-style-type:disc'>x<li>x<li style='visibility:hidden'>x<li>x</ol>\
                <ol start=2147483647><li>x</ol>";
    let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
    append(&mut doc, "ol", "<li>x<b>x</b><li>x", false);
    let _ = doc.render(400.0);
    doc.draw(DrawContext::default(), 0.0, 0.0, None);
    assert_eq!(*markers.borrow(), "3.4.1.2.6.8.9.10.2147483647.");
}

/// Every variable has twice the tokens of the one before.
fn doubling_vars(count: usize) -> String {
    let double = |i| format!("--a{i}:var(--a{0}) var(--a{0});", i - 1);
    "--a0:x x;".to_string() + &(1..count).map(double).collect::<String>()
}

/// Styles that are replaced give their share of the limit for copied styles back.
/// The var() expansions, the copy of `--copy` and the text before `p` each cost over 1/150 of it.
fn restyle(restyle: fn(&mut Document, &Cell<f32>, usize)) {
    let mut container = ImportLoop::default();
    let width = container.1.clone();
    let html = format!(
        "<style>body{{margin:0;{}}}div{{height:100px}}\
         p{{margin:0;height:100px;--b1:var(--a14);--b2:var(--a14);--b3:var(--a14);--size:20px;font-size:var(--size)}}\
         p{{--copy:{}}}p::before{{content:'{}'}}p[a]::before{{content:attr(a)'{}'}}\
         @media (max-width:100px){{p{{color:blue}}}}\
         p:hover{{color:red}}</style><div><p>x</div>",
        doubling_vars(15),
        "x ".repeat(100_000),
        "y".repeat(8_000),
        "z".repeat(8_000),
    );
    let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
    let _ = doc.render(400.0);
    for i in 0..150 {
        restyle(&mut doc, &width, i);
        let p = doc.root().unwrap().select_one("p").unwrap();
        assert_eq!(p.font_size(), 20.0, "restyle {i}");
        assert_eq!(p.get_text().len(), 8_001, "restyle {i}");
    }
}

/// Expansions that a style still holds stay charged when the styles are computed again.
fn restyle_held() {
    let vars = doubling_vars(15);
    let mut container = ImportLoop::default();
    let html = format!("<style>:root{{{vars}}}</style>{}", "<p>x".repeat(400));
    let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
    for i in 0..6 {
        let css = format!("p{{--b{i}:var(--a14)}}");
        doc.add_stylesheet(&css, None, None).unwrap();
    }
    drop(doc);

    // Elements with this display value keep their style when it is refreshed.
    let mut container = ImportLoop::default();
    let width = container.1.clone();
    let html = format!(
        "<style>:root{{{vars}}}p{{display:inline-text;--b:var(--a14)}}\
         @media (max-width:100px){{div{{color:red}}}}</style><div></div>"
    );
    let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
    for i in 0..6 {
        append(&mut doc, "div", &"<p>x".repeat(400), false);
        width.set(200.0 * ((i + 1) % 2) as f32);
        assert!(doc.media_changed());
    }
    assert!(peak_memory_mb() < 2_500, "{} MB", peak_memory_mb());
}

/// Replaced tables give their cells back, and rows elsewhere still accept cells.
fn grid_replaced() {
    let mut container = ImportLoop::default();
    let html = "<div><p>x</div><table><tr id=row><td>x</table>";
    let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
    let rows = "<tr>".repeat(18);
    let table = format!("<table><tr><td colspan=1000>x{rows}<tr><td><p>x</table>");
    for i in 0..100 {
        append(&mut doc, "div", &table, true);
        let _ = doc.render(400.0);
        let cell = doc.root().unwrap().select_one("p").unwrap();
        assert!(
            cell.placement().width > 0.0,
            "last row dropped in table {i}"
        );
    }
    append(&mut doc, "#row", "y", false);
    let _ = doc.render(400.0);
    assert!(doc.root().unwrap().get_text().contains('y'));
}

/// 0 where /proc is missing.
fn peak_memory_mb() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status.lines().find_map(|l| l.strip_prefix("VmHWM:"));
    let kb = peak.and_then(|l| l.trim().trim_end_matches(" kB").parse::<usize>().ok());
    kb.unwrap_or(0) / 1024
}

/// Formatting elements closed by `</p>` are opened again below the second deep stack.
fn deep_reopened() {
    let formatting: String = (0..500).map(|i| format!("<b id=i{i}>")).collect();
    let divs = "<div>".repeat(500);
    renders(&format!(
        "<style>b,div{{display:flex}}</style><p>{formatting}</p>{divs}x"
    ));
}

fn content_on_every_element(content: &str) {
    lays_out(&format!(
        "<style>p::before{{content:{content}}}</style>{}",
        "<p>x".repeat(3_000)
    ));
    assert!(peak_memory_mb() < 2_500, "{} MB", peak_memory_mb());
}

/// Items that are not laid out for lack of budget are not drawn anywhere.
fn budget_blank(open: &str, close: &str) {
    let bg = "style='background:#010203'";
    let abs = "position:absolute;background:#010203";
    let after = [
        format!("x <b {bg}>x</b> <span style='display:inline-block;background:#010203'>x</span>"),
        format!("<p {bg}>x</p><ol {bg}><li>x</ol><ul><li>x</ul>"),
        format!("<table {bg}><caption {bg}>x</caption><tr {bg}><td {bg}>x</table>"),
        "<div style='display:flex;border:5px solid red'><p>x</p></div>".to_string(),
        format!("<div style='float:left;background:#010203'>x</div><div style='{abs}'>x</div>"),
        format!("<div style='{abs};top:9px;left:9px;right:9px;height:9px'>x</div>"),
        "<div style='position:fixed;bottom:9px;width:9px;background:#010203'>x</div>".to_string(),
        "<div style='position:relative;top:9px;background:#010203'>x</div>".to_string(),
    ];
    for after in &after {
        assert!(!is_blank(render(after).pixels()), "blank: {after}");
    }
    let deep = open.repeat(20) + &close.repeat(20);
    let html = format!(
        "<body style='margin:0'><div style='height:20px;background:#010203'></div>\
         <table width='100%'><caption {bg}>x</caption><tr><td>{deep}<td {bg}>x<tr {bg}><td {bg}>x</table>{}",
        after.concat()
    );
    let container = render(&html);
    let (first, rest) = container.pixels().split_at(20 * 400 * 4);
    assert!(first.chunks(4).all(|p| p == [1, 2, 3, 255]));
    assert!(is_blank(rest));
}

fn is_blank(pixels: &[u8]) -> bool {
    pixels.iter().all(|p| *p == 0)
}

/// Every float looks for its place among the ones before it.
fn floats() {
    for (css, after) in [
        (
            "",
            "<div style='overflow:hidden;background:#010203'>x</div>",
        ),
        (
            "clear:left",
            "x <img src=a style='border:9px solid #010203'>",
        ),
        (
            "width:60%",
            "<table style='background:#010203'><tr><td>x</table>",
        ),
    ] {
        let style = format!("p{{float:left;margin:0;width:3px;height:3px;background:red;{css}}}");
        let floats = "<p></p>".repeat(70_000);
        let html = format!("<style>{style}</style>{floats}{after}");
        let mut container = PixbufContainer::new(400, 300);
        let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
        for width in [300.0, 400.0] {
            let _ = doc.render(width);
        }
        doc.draw(DrawContext::default(), 0.0, 0.0, None);
        drop(doc);
        let painted = |color| container.pixels().chunks(4).any(|p| p == color);
        assert!(painted([255, 0, 0, 255]), "{css}");
        // What comes after the last float with a place is left out.
        assert!(!painted([1, 2, 3, 255]), "{css}");
    }
}

/// A flex container only expects boxes that are blocks.
fn append_flex() {
    for display in ["flex", "inline-flex"] {
        for fragment in [
            "x y",
            "<b>x</b> <i style='float:left'>y</i>",
            "<b>x<p>y</p></b>",
            "<br><img src=a>",
            "<i style='display:table-cell'>x</i><tr>y",
            "<i style='position:absolute'>x</i>",
            "<i style='display:flex'>x</i>",
        ] {
            let html =
                format!("<style>*:hover{{color:red}}</style><div style='display:{display}'>x");
            let mut container = PixbufContainer::new(400, 300);
            let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
            for replace in [false, false, true] {
                append(&mut doc, "div", fragment, replace);
                let _ = doc.render(400.0);
                doc.on_mouse_over(3.0, 3.0, 3.0, 3.0);
                doc.on_scroll(1.0, 1.0, 3.0, 3.0, 3.0, 3.0);
                doc.draw(DrawContext::default(), 0.0, 0.0, None);
            }
        }
    }
}

/// A fragment counts from the level of its parent.
fn deep_fragment() {
    let mut container = PixbufContainer::new(400, 300);
    let html = "<div style='display:flex'>".repeat(500) + "<p>x";
    let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
    let fragment = "<div style='display:flex'>".repeat(100_000);
    append(&mut doc, "p", &fragment, false);
    let _ = doc.render(400.0);
    doc.draw(DrawContext::default(), 0.0, 0.0, None);
}

fn append(doc: &mut Document, parent: &str, html: &str, replace: bool) {
    let parent = doc.root().unwrap().select_one(parent).unwrap();
    // An element borrows the document, which is about to be borrowed mutably.
    let parent: Element<'static> = unsafe { std::mem::transmute(parent) };
    doc.append_children_from_string(&parent, html, replace)
        .unwrap();
}

/// Every render() starts with a full budget and shows what the one before had to skip.
fn budget_refilled() {
    let deep = "<table><tr><td>".repeat(20) + &"</table>".repeat(20);
    let html = format!("<div>{deep}</div><p style='background:#010203'>x</p>");
    let mut container = PixbufContainer::new(400, 300);
    let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
    let height = |doc: &Document| {
        let p = doc.root().unwrap().select_one("p").unwrap();
        p.placement().height
    };
    let _ = doc.render(400.0);
    assert_eq!(height(&doc), 0.0);

    append(&mut doc, "div", "x", true);
    let _ = doc.render(400.0);
    assert!(height(&doc) > 0.0);
    doc.draw(DrawContext::default(), 0.0, 0.0, None);
    drop(doc);
    assert!(container.pixels().chunks(4).any(|p| p == [1, 2, 3, 255]));
}

/// The cell limit of a document starts over when a media change rebuilds the layout tree.
fn grid_rebuilt() {
    let mut container = ImportLoop::default();
    let width = container.1.clone();
    let html = format!(
        "<style>@media (max-width:300px){{p{{color:red}}}}</style>\
         <table><tr><td colspan=1000>x{}<tr><td><p>x</table>",
        "<tr>".repeat(600)
    );
    let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
    for changed in [400.0, 200.0, 400.0] {
        width.set(changed);
        assert!(doc.media_changed());
        let _ = doc.render(400.0);
        let cell = doc.root().unwrap().select_one("p").unwrap();
        assert!(cell.placement().width > 0.0, "last row dropped");
    }
}

/// Clips as large as a tall page, inside of each other and side by side.
fn clip_tall() {
    for radius in ["0", "50%"] {
        let open = format!("<div style='overflow:hidden;height:15999px;border-radius:{radius}'>");
        let paint = "<p style='margin:0;height:9px;background:#0f08'>x</p>";
        let nested = format!("{open}{paint}").repeat(50);
        let close = "</div><div style='margin-top:-15990px'></div>";
        let siblings = format!("{open}{paint}{close}").repeat(300);
        for html in [nested, siblings] {
            let pixels = render_to_rgba(&html, 200, 16_000);
            assert!(!is_blank(&pixels));
        }
    }
}

/// An inline element with overflow keeps the clip of the element around it.
fn inline_clip() {
    let container = render(
        "<body style='margin:0'><div style='overflow:hidden;height:20px'>\
         <p style='margin:0'><span style='overflow:hidden'>x</span></p>\
         <div style='height:100px;background:#010203'></div></div>",
    );
    let painted = |y: usize| container.pixels()[y * 400 * 4..][..4] == [1, 2, 3, 255];
    assert!(!painted(50), "painted outside the clip");
}

/// Attribute names go into a table that all threads share.
fn threads() {
    thread::scope(|s| {
        for t in 0..8 {
            s.spawn(move || {
                for i in 0..20 {
                    let names = (0..200).map(|n| format!("a{t}-{i}-{n}"));
                    let css: String = names
                        .clone()
                        .map(|n| format!("[{n}]{{color:red}}"))
                        .collect();
                    let tags: String = names.map(|n| format!("<p {n}=1>")).collect();
                    let last = format!("a{t}-{i}-199");
                    assert!(has_attribute(&format!("<style>{css}</style>{tags}"), &last));
                }
            });
        }
    });
}

/// A selection can outlive its document.
fn selection_dropped() {
    for (x, text) in [(40.0, "Hello"), (300.0, "Hello World")] {
        let mut container = PixbufContainer::new(400, 300);
        let measure = container.text_measure_fn();
        let html = "<body style='margin:0'>Hello World";
        let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
        let _ = doc.render(400.0);
        let mut selection = Selection::new();
        selection.start_at(&doc, &measure, 1.0, 5.0, 1.0, 5.0);
        selection.extend_to(&doc, &measure, x, 5.0, x, 5.0);
        assert!(text.starts_with(&selection.selected_text().unwrap()));
        assert!(!selection.rectangles().is_empty());

        drop(doc);
        assert_eq!(selection.selected_text(), None);
        assert!(selection.rectangles().is_empty());
    }
}

/// Every restyle replaces the text inside `::before`.
fn selection_hover() {
    let mut container = PixbufContainer::new(400, 300);
    let measure = container.text_measure_fn();
    let html = "<style>body,p{margin:0}a:hover{color:red}a::before{content:'prefix '}</style>\
                <p><a href=x>link</a></p><p>other words</p>";
    let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
    let _ = doc.render(400.0);
    assert!(doc.on_mouse_over(5.0, 5.0, 5.0, 5.0));
    let mut selection = Selection::new();
    selection.start_at(&doc, &measure, 5.0, 5.0, 5.0, 5.0);
    selection.extend_to(&doc, &measure, 300.0, 30.0, 300.0, 30.0);
    assert!(selection.selected_text().unwrap().ends_with("other words"));

    assert!(doc.on_mouse_over(390.0, 290.0, 390.0, 290.0));
    assert_eq!(selection.selected_text(), None);
    selection.extend_to(&doc, &measure, 300.0, 30.0, 300.0, 30.0);
    assert_eq!(selection.selected_text(), None);
    assert!(selection.rectangles().is_empty());
}

fn selection_words() {
    let mut container = PixbufContainer::new(400, 300);
    let measure = container.text_measure_fn();
    let html = format!("<body style='margin:0'>{}", "word ".repeat(5_000));
    let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
    let _ = doc.render(400.0);
    let bottom = doc.height() - 5.0;
    let mut selection = Selection::new();
    selection.start_at(&doc, &measure, 390.0, bottom, 390.0, bottom);
    selection.extend_to(&doc, &measure, 0.0, 5.0, 0.0, 5.0);
    assert_eq!(selection.selected_text().unwrap(), html[23..].trim_end());
    assert_eq!(selection.rectangles().len(), 5_000);
}

fn image_tiles() {
    // 256x256 px.
    let gif =
        b"GIF89a\0\x01\0\x01\x80\0\0\xff\xff\xff\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
    let lengths = ["1px", "0", "0.001px", "-1e9px", "1e9px", "1e39px", "1e30%"];
    let mut boxes = String::new();
    for repeat in ["repeat", "repeat-x", "repeat-y", "no-repeat"] {
        for length in lengths {
            for css in [
                format!("background-size:{length}"),
                format!("background-size:{length} 5px"),
                format!("background-position:{length} {length}"),
                format!("width:{length};border-radius:{length}"),
                format!("padding:{length}"),
            ] {
                for image in [
                    "url(i)",
                    "linear-gradient(red,blue)",
                    "radial-gradient(red,blue)",
                ] {
                    boxes += &format!("<p style='background:{image} {repeat};{css}'></p>");
                }
            }
        }
    }
    let marker = "<p style='background:#010203;height:300px'>";
    let html =
        format!("<style>p{{position:absolute;top:0;width:99%;height:9px}}</style>{boxes}{marker}");
    for scale in [0.1, 1.0, 1.5, 3.0] {
        let mut container = PixbufContainer::new_with_scale(40, 30, scale);
        container.load_image_data("i", gif);
        let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
        assert!(doc.render(400.0) > 0.0);
        doc.draw(DrawContext::default(), 0.0, 0.0, None);
        drop(doc);
        let mut pixels = container.pixels().chunks(4);
        assert!(pixels.any(|p| p == [1, 2, 3, 255]), "scale {scale}");
    }
}

/// Elements that `</p>` closes and every following `<p>` opens again.
fn unclosed_bold(count: usize, attributes: &str) -> String {
    let tags: String = (0..count)
        .map(|i| format!("<b id={i} {attributes}>"))
        .collect();
    format!("<p>{tags}</p>")
}

/// Infinity and NaN would leave the element without a usable size.
fn number_range() {
    let mut container = ImportLoop::default();
    let html = "<div style='width:1e39px;height:1e39px'></div><p style='width:0e999px'>x";
    let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
    let _ = doc.render(400.0);
    let root = doc.root().unwrap();
    for selector in ["div", "p"] {
        let placement = root.select_one(selector).unwrap().placement();
        assert!(placement.width < 3e9, "{selector}: {placement:?}");
        assert!(placement.height < 3e9, "{selector}: {placement:?}");
    }
    drop(doc);

    let square = "position:absolute;top:0;left:0;width:9px;height:9px";
    let container = render(&format!(
        "x<div style='{square};z-index:2147483647;background:#010203'></div>\
         <div style='{square};z-index:1;background:red'></div>"
    ));
    assert_eq!(container.pixels()[..4], [1, 2, 3, 255]);
}

/// `count` elements with a copy of `declaration` each.
fn copied(declaration: &str, count: usize) {
    let html = "<p>x".repeat(count);
    lays_out(&format!("<style>p{{{declaration}}}</style>{html}"));
    assert!(peak_memory_mb() < 2_800, "{} MB", peak_memory_mb());
}

/// Like `renders()`, without the time it takes to shape and draw text.
fn lays_out(html: &str) {
    let mut container = ImportLoop::default();
    let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
    let width = doc.render(400.0);
    assert!(width > 0.0, "laid out {width} wide");
}

fn nested(tag: &str, depth: usize) -> String {
    format!("{}x", tag.repeat(depth))
}

fn grid(n: usize) -> String {
    let columns = "<td>x".repeat(n);
    format!("<table>{}</table>", format!("<tr>{columns}").repeat(n))
}

fn render(html: &str) -> PixbufContainer {
    let mut container = PixbufContainer::new(400, 300);
    let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
    // The C wrapper swallows C++ exceptions; a layout that ran out of memory reports size 0.
    let width = doc.render(400.0);
    let height = doc.height();
    assert!(width > 0.0 && height > 0.0, "laid out as {width}x{height}");
    doc.draw(DrawContext::default(), 0.0, 0.0, None);
    drop(doc);
    container
}

fn renders(html: &str) {
    render(html);
}

/// Requires that text following `html` is drawn within the 400x300 canvas.
fn paints_after(html: &str) {
    // Inline, because block backgrounds are painted before any text.
    let marker = "<p><span style='background:#010203'>x</span></p>";
    let container = render(&format!("{html}{marker}"));
    let painted = container.pixels().chunks(4).any(|p| p == [1, 2, 3, 255]);
    assert!(painted, "nothing painted after the element under test");
}

fn main() -> ExitCode {
    if let Ok(name) = env::var("HOSTILE_CASE") {
        let case = CASES.iter().find(|c| c.0 == name).expect("unknown case").1;
        // A spawned thread has a 2 MiB stack unless RUST_MIN_STACK is set.
        return match thread::spawn(case).join() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::from(101),
        };
    }

    let filter = env::args().nth(1).filter(|a| !a.starts_with('-'));
    let names: Vec<&str> = CASES
        .iter()
        .map(|c| c.0)
        .filter(|name| filter.as_ref().is_none_or(|f| name.contains(f.as_str())))
        .collect();
    let next = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    thread::scope(|s| {
        for _ in 0..thread::available_parallelism().map_or(1, |n| n.get()) {
            s.spawn(|| {
                while let Some(name) = names.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let start = Instant::now();
                    let result = run_child(name);
                    let elapsed = start.elapsed();
                    match result {
                        Ok(()) => println!("hostile {name} ... ok ({elapsed:.1?})"),
                        Err(reason) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            println!("hostile {name} ... FAILED ({elapsed:.1?}): {reason}");
                        }
                    }
                }
            });
        }
    });

    let failed = failed.into_inner();
    println!("hostile: {} passed, {failed} failed", names.len() - failed);
    ExitCode::from(u8::from(failed > 0))
}

fn run_child(name: &str) -> Result<(), String> {
    let exe = env::current_exe().unwrap();
    let no_limit = env::var_os("HOSTILE_NO_LIMIT").is_some();
    let mut command = if cfg!(target_os = "linux") && !no_limit {
        let mut sh = Command::new("sh");
        sh.arg("-c")
            .arg("ulimit -v 4000000 && ulimit -S -t 60 && ulimit -c 0 && exec \"$0\"")
            .arg(exe);
        sh
    } else {
        Command::new(exe)
    };
    let mut child = command
        .env("HOSTILE_CASE", name)
        .env("RUST_BACKTRACE", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Drained on its own thread, so a child with a lot of output doesn't block on a full pipe.
    let mut pipe = child.stderr.take().unwrap();
    let stderr = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    });

    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if !no_limit && start.elapsed() > DEADLINE {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        thread::sleep(Duration::from_millis(10));
    };

    let reason = match status {
        Some(status) if status.success() => return Ok(()),
        Some(status) if status.code() == Some(101) => "panic or failed check".to_string(),
        Some(status) => status.to_string(),
        None => format!("timeout after {DEADLINE:?}"),
    };
    let stderr = stderr.join().unwrap();
    let stderr = String::from_utf8_lossy(&stderr);
    let lines: Vec<&str> = stderr.lines().collect();
    let tail = lines[lines.len().saturating_sub(STDERR_LINES)..].join("\n    ");
    Err(format!("{reason}\n    {tail}"))
}
