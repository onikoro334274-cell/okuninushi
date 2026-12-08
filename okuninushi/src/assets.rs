//! Static assets served by the app itself.
//!
//! The application stylesheet lives here as one external file,
//! served at `/assets/app.css` — the same pattern as
//! `/assets/kanban.js`. Keeping all design CSS in an external file
//! means no page needs a `<style>` block or design-related inline
//! `style` attributes, so the CSP (`default-src 'self'`, no inline
//! script allowance) stays exactly as it was. The only inline
//! styles left in the markup are data-driven geometry (gantt bar
//! positions, wiki TOC indentation), not design.
//!
//! The GitLab-style color palette is defined through shared
//! CSS custom properties.
//! The `--gitlab-orange` token (#FC6D26) is the primary accent
//! (primary buttons are orange pills), `--gitlab-aubergine` #554488
//! is the supporting brand color (links and emphasis, used as
//! points, never flooded), `--gitlab-black` #171321 for the dark
//! header band, `--gitlab-surface` #F8F5FF and `--gitlab-border`
//! #E4DFF1 give surfaces and borders their purple tint, and
//! `--gitlab-ink` #1F1F2D / `--gitlab-muted` #667085 are the text
//! colors. The reference's explicit "don't make it generic cloud
//! SaaS blue" is honored: there is no blue accent anywhere.

use kunitokotachi::{Request, Response};

use crate::AppState;

pub async fn app_css_asset(_state: AppState, _req: Request) -> Response {
    Response::bytes(200, "text/css; charset=utf-8", APP_CSS.as_bytes().to_vec())
}

/// The application icon (user-supplied, `branding/` in the
/// source tree), embedded the same way the locale files are:
/// the 256 px PNG for the header brand and the PNG icon link,
/// and the multi-size ICO for `/favicon.ico`. Served without
/// authentication, like the other static assets.
pub const ICON_PNG: &[u8] = include_bytes!("../../branding/okuninushi-icon-256.png");
pub const FAVICON_ICO: &[u8] = include_bytes!("../../branding/okuninushi-favicon.ico");

/// GET /assets/icon-256.png — the header brand icon.
pub async fn icon_asset(_state: AppState, _req: Request) -> Response {
    Response::bytes(200, "image/png", ICON_PNG.to_vec())
        .header("cache-control", "public, max-age=86400")
}

/// GET /favicon.ico — the browser-default icon location.
pub async fn favicon_asset(_state: AppState, _req: Request) -> Response {
    Response::bytes(200, "image/x-icon", FAVICON_ICO.to_vec())
        .header("cache-control", "public, max-age=86400")
}

/// GET /assets/nav.js — the header navigation toggle script, the
/// same external-file pattern as kanban.js (the CSP allows no
/// inline scripts). It carries no secrets and is served without
/// authentication, like any static file.
pub async fn nav_js_asset(_state: AppState, _req: Request) -> Response {
    Response::bytes(200, "text/javascript; charset=utf-8", NAV_JS.as_bytes().to_vec())
}

/// GET /assets/keys.js — keyboard shortcuts, same
/// external-file pattern and no-auth static delivery as nav.js.
pub async fn keys_js_asset(_state: AppState, _req: Request) -> Response {
    Response::bytes(200, "text/javascript; charset=utf-8", KEYS_JS.as_bytes().to_vec())
}

/// GET /assets/scope.js — the runner project-scope picker on the
/// admin runners page, same external-file pattern and no-auth
/// static delivery as nav.js.
pub async fn scope_js_asset(_state: AppState, _req: Request) -> Response {
    Response::bytes(200, "text/javascript; charset=utf-8", SCOPE_JS.as_bytes().to_vec())
}

pub const SCOPE_JS: &str = r##"// Okuninushi runner project-scope picker (admin runners page).
// Enhances each [data-scope-box]: the filter input hides project
// labels whose key does not contain the query, select-all /
// clear-all apply to the labels the filter currently shows, and
// the count line tracks how many boxes are checked. Without this
// script the picker is a plain checkbox form and still works.
(function () {
  function wire(box) {
    var filter = box.querySelector('[data-scope-filter]');
    var count = box.querySelector('[data-scope-count]');
    var items = Array.prototype.slice.call(
      box.querySelectorAll('[data-scope-item]'));
    var boxes = items.map(function (item) {
      return item.querySelector('input[type="checkbox"]');
    });
    function visible(item) { return !item.hidden; }
    function refreshCount() {
      if (!count) { return; }
      var selected = boxes.filter(function (b) { return b.checked; }).length;
      var template = count.getAttribute('data-template') || '';
      count.textContent = template
        .replace('{selected}', String(selected))
        .replace('{total}', String(boxes.length));
    }
    if (filter) {
      filter.addEventListener('input', function () {
        var q = filter.value.trim().toLowerCase();
        items.forEach(function (item) {
          var key = (item.getAttribute('data-scope-item') || '').toLowerCase();
          item.hidden = q !== '' && key.indexOf(q) === -1;
        });
      });
    }
    function setVisible(value) {
      items.forEach(function (item, i) {
        if (visible(item)) { boxes[i].checked = value; }
      });
      refreshCount();
    }
    var all = box.querySelector('[data-scope-all]');
    var none = box.querySelector('[data-scope-none]');
    if (all) { all.addEventListener('click', function () { setVisible(true); }); }
    if (none) { none.addEventListener('click', function () { setVisible(false); }); }
    boxes.forEach(function (b) {
      b.addEventListener('change', refreshCount);
    });
    refreshCount();
  }
  document.querySelectorAll('[data-scope-box]').forEach(wire);
})();
"##;

pub const NAV_JS: &str = r##"// Okuninushi global menu toggle.
// The header hamburger button opens and closes the global menu
// panel (#global-menu), which aggregates the user-level
// destinations. Escape closes it, a click outside closes it, and
// opening it moves focus to its first link. The sidebar is not
// driven by this script at all: it keeps the plain CSS layout
// (a strip at narrow widths) with or without JS. Without this
// script the panel simply stays hidden and the topbar and
// sidebar remain the navigation.
(function () {
  var toggle = document.getElementById('nav-toggle');
  var menu = document.getElementById('global-menu');
  if (!toggle || !menu) { return; }
  document.body.classList.add('js-nav');
  function isOpen() { return !menu.hidden; }
  function setOpen(open) {
    menu.hidden = !open;
    toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
  }
  toggle.addEventListener('click', function (ev) {
    ev.stopPropagation();
    var open = !isOpen();
    setOpen(open);
    if (open) {
      var first = menu.querySelector('a');
      if (first) { first.focus(); }
    }
  });
  document.addEventListener('click', function (ev) {
    if (!isOpen()) { return; }
    if (menu.contains(ev.target) || toggle.contains(ev.target)) { return; }
    setOpen(false);
  });
  document.addEventListener('keydown', function (ev) {
    if (ev.key === 'Escape' && isOpen()) {
      setOpen(false);
      toggle.focus();
    }
  });
  setOpen(false);
})();

// Repository branch switcher: choosing a branch submits its GET
// form at once, so the reader lands on the same page and path at
// the new branch. The form's submit button covers the no-JS case
// and is hidden by CSS once scripts run (body.js-nav).
(function () {
  var selects = document.querySelectorAll('select[data-branch-switch]');
  for (var i = 0; i < selects.length; i++) {
    selects[i].addEventListener('change', function () {
      if (this.form) { this.form.submit(); }
    });
  }
})();

// Repository clone popover: the clone button opens and closes
// the panel with the HTTPS / SSH clone URLs, the tabs switch
// which URL is shown, and the copy button copies the visible
// URL. Pages without a clone panel are left completely alone.
(function () {
  var boxes = document.querySelectorAll('.clone-box');
  if (!boxes.length) { return; }
  function closeAll(except) {
    for (var i = 0; i < boxes.length; i++) {
      if (boxes[i] === except) { continue; }
      var panel = boxes[i].querySelector('.clone-panel');
      var toggle = boxes[i].querySelector('.clone-toggle');
      if (panel) { panel.hidden = true; }
      if (toggle) { toggle.setAttribute('aria-expanded', 'false'); }
    }
  }
  for (var i = 0; i < boxes.length; i++) {
    (function (box) {
      var toggle = box.querySelector('.clone-toggle');
      var panel = box.querySelector('.clone-panel');
      if (!toggle || !panel) { return; }
      toggle.addEventListener('click', function (ev) {
        ev.stopPropagation();
        var open = panel.hidden;
        closeAll(box);
        panel.hidden = !open;
        toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
      });
      var tabs = box.querySelectorAll('.clone-tab');
      var urls = box.querySelectorAll('.clone-url');
      for (var t = 0; t < tabs.length; t++) {
        tabs[t].addEventListener('click', function () {
          var proto = this.getAttribute('data-clone-tab');
          for (var a = 0; a < tabs.length; a++) {
            tabs[a].classList.toggle('active', tabs[a] === this);
          }
          for (var u = 0; u < urls.length; u++) {
            urls[u].hidden = urls[u].getAttribute('data-clone-url') !== proto;
          }
        });
      }
      var copy = box.querySelector('.clone-copy');
      if (copy) {
        copy.addEventListener('click', function () {
          var input = null;
          for (var u = 0; u < urls.length; u++) {
            if (!urls[u].hidden) { input = urls[u]; break; }
          }
          if (!input) { return; }
          function done() {
            var original = copy.getAttribute('data-copy-label') || copy.textContent;
            copy.setAttribute('data-copy-label', original);
            copy.textContent = copy.getAttribute('data-copied') || original;
            setTimeout(function () { copy.textContent = original; }, 1600);
          }
          // Fallback for non-secure contexts (plain http://, where
          // navigator.clipboard does not exist): copy through a
          // temporary textarea and execCommand('copy'), which works
          // on http as long as it runs inside the click handler.
          // The text is the visible input's value, so what is
          // copied always matches the URL on display (HTTPS / SSH
          // tab). When even that fails, leave the URL selected in
          // its input so the user can copy it by hand.
          function fallback() {
            var ta = document.createElement('textarea');
            ta.value = input.value;
            ta.setAttribute('readonly', '');
            ta.style.position = 'fixed';
            ta.style.top = '0';
            ta.style.opacity = '0';
            document.body.appendChild(ta);
            ta.select();
            ta.setSelectionRange(0, ta.value.length);
            var ok = false;
            try { ok = document.execCommand('copy'); } catch (e) { ok = false; }
            document.body.removeChild(ta);
            if (ok) { done(); return; }
            input.focus();
            input.select();
          }
          if (navigator.clipboard && navigator.clipboard.writeText) {
            navigator.clipboard.writeText(input.value).then(done, fallback);
          } else {
            fallback();
          }
        });
      }
    })(boxes[i]);
  }
  document.addEventListener('click', function (ev) {
    for (var i = 0; i < boxes.length; i++) {
      if (boxes[i].contains(ev.target)) { return; }
    }
    closeAll(null);
  });
  document.addEventListener('keydown', function (ev) {
    if (ev.key === 'Escape') { closeAll(null); }
  });
})();

// Okuninushi blob-page "copy file content" buttons: fetch the
// raw file, then copy it with the same Clipboard-API +
// execCommand fallback strategy as the clone box (the fallback
// keeps it working on plain http://, where navigator.clipboard
// does not exist). The button label swaps to its data-copied
// text for a moment on success.
(function () {
  var btns = document.querySelectorAll('.copy-file-btn');
  function fallbackCopy(text, done) {
    var ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.position = 'fixed';
    ta.style.top = '0';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    ta.setSelectionRange(0, ta.value.length);
    var ok = false;
    try { ok = document.execCommand('copy'); } catch (e) { ok = false; }
    document.body.removeChild(ta);
    if (ok) { done(); }
  }
  for (var i = 0; i < btns.length; i++) {
    (function (btn) {
      btn.addEventListener('click', function () {
        var url = btn.getAttribute('data-url');
        if (!url) { return; }
        fetch(url, { credentials: 'same-origin' })
          .then(function (r) { return r.text(); })
          .then(function (text) {
            function done() {
              var original = btn.getAttribute('data-copy-label') || btn.textContent;
              btn.setAttribute('data-copy-label', original);
              btn.textContent = btn.getAttribute('data-copied') || original;
              setTimeout(function () { btn.textContent = original; }, 1600);
            }
            if (navigator.clipboard && navigator.clipboard.writeText) {
              navigator.clipboard.writeText(text).then(done, function () {
                fallbackCopy(text, done);
              });
            } else {
              fallbackCopy(text, done);
            }
          })
          .catch(function () { /* leave the label unchanged */ });
      });
    })(btns[i]);
  }
})();

// Project settings: highlight the section navigation entry for
// the card currently in view (scrollspy). Purely decorative —
// the anchor links work without it.
(function () {
  var nav = document.querySelector('.settings-nav');
  if (!nav || !('IntersectionObserver' in window)) { return; }
  var links = {};
  nav.querySelectorAll('a[href^="#"]').forEach(function (a) {
    links[a.getAttribute('href').slice(1)] = a;
  });
  var visible = {};
  var obs = new IntersectionObserver(function (entries) {
    entries.forEach(function (e) {
      visible[e.target.id] = e.isIntersecting;
    });
    var current = null;
    document.querySelectorAll('.settings-card[id]').forEach(function (card) {
      if (visible[card.id]) { current = card.id; }
    });
    nav.querySelectorAll('a').forEach(function (a) {
      a.classList.toggle('active', links[current] === a);
    });
  }, { rootMargin: '-20% 0px -70% 0px' });
  document.querySelectorAll('.settings-card[id]').forEach(function (card) {
    obs.observe(card);
  });
})();
"##;

pub const KEYS_JS: &str = r##"// Okuninushi keyboard shortcuts (Linear/GitHub pattern).
// Loaded only on signed-in pages, as an external file like nav.js
// (the CSP allows no inline scripts). The set is deliberately
// small and navigation-only: no key ever confirms a destructive
// action (delete, merge, ...). Shortcuts never fire while the
// user is typing — a focused input, textarea, select or editable
// element disables them — and never with Ctrl/Meta/Alt held, so
// browser and OS shortcuts always win.
(function () {
  var help = document.getElementById('kbd-help');

  function typingTarget(el) {
    if (!el) { return false; }
    if (el.isContentEditable) { return true; }
    var tag = el.tagName;
    return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT';
  }
  function helpOpen() { return help && !help.hidden; }
  function setHelp(open) {
    if (!help) { return; }
    help.hidden = !open;
    if (open) {
      var btn = document.getElementById('kbd-help-close');
      if (btn) { btn.focus(); }
    }
  }

  // Sidebar links are the canonical global navigation; resolving
  // targets through them keeps the keys bound to destinations
  // that actually exist in the current UI.
  function navTo(path) {
    var links = document.querySelectorAll('#sidenav a[href]');
    for (var i = 0; i < links.length; i++) {
      if (links[i].getAttribute('href') === path) {
        window.location.href = path;
        return true;
      }
    }
    return false;
  }
  // The project sidebar (rendered on project pages) provides
  // the project-scoped destinations the same way.
  function tabTo(suffix) {
    var links = document.querySelectorAll('.pnav a[href]');
    for (var i = 0; i < links.length; i++) {
      var href = links[i].getAttribute('href');
      if (href && href.length >= suffix.length &&
          href.slice(href.length - suffix.length) === suffix) {
        window.location.href = href;
        return true;
      }
    }
    return false;
  }

  // j/k row movement in tables marked data-kbd-list (the issue
  // list and the triage view). Enter follows the row's first link.
  var focusRow = -1;
  function listRows() {
    var table = document.querySelector('table[data-kbd-list]');
    if (!table) { return []; }
    var rows = table.querySelectorAll('tbody tr');
    var out = [];
    for (var i = 0; i < rows.length; i++) {
      if (rows[i].querySelector('a[href]')) { out.push(rows[i]); }
    }
    return out;
  }
  function highlight(rows, idx) {
    for (var i = 0; i < rows.length; i++) {
      rows[i].classList.toggle('kbd-focus', i === idx);
    }
    if (idx >= 0 && rows[idx]) {
      rows[idx].scrollIntoView({ block: 'nearest' });
    }
  }
  function moveFocus(delta) {
    var rows = listRows();
    if (!rows.length) { return false; }
    if (focusRow < 0) {
      focusRow = delta > 0 ? 0 : rows.length - 1;
    } else {
      focusRow = Math.min(rows.length - 1, Math.max(0, focusRow + delta));
    }
    highlight(rows, focusRow);
    return true;
  }
  function openFocused() {
    var rows = listRows();
    if (focusRow < 0 || focusRow >= rows.length) { return false; }
    var link = rows[focusRow].querySelector('a[href]');
    if (!link) { return false; }
    window.location.href = link.getAttribute('href');
    return true;
  }

  // u: from an issue or PR detail back to its list. The list URL
  // is the detail URL minus the trailing number segment.
  function backToList() {
    var m = window.location.pathname.match(
      /^(\/.+\/(?:issues|pulls))\/\d+$/);
    if (m) { window.location.href = m[1]; return true; }
    return false;
  }

  var pendingG = false;
  var gTimer = null;
  function clearG() {
    pendingG = false;
    if (gTimer) { clearTimeout(gTimer); gTimer = null; }
  }
  function armG() {
    clearG();
    pendingG = true;
    gTimer = setTimeout(clearG, 1000);
  }

  document.addEventListener('keydown', function (ev) {
    if (ev.ctrlKey || ev.metaKey || ev.altKey) { return; }
    var key = ev.key;
    if (helpOpen()) {
      if (key === 'Escape' || key === '?') {
        ev.preventDefault();
        setHelp(false);
      }
      return;
    }
    if (typingTarget(ev.target) || typingTarget(document.activeElement)) {
      return;
    }
    if (key === '?') {
      ev.preventDefault();
      setHelp(true);
      return;
    }
    if (pendingG) {
      clearG();
      var dest = false;
      if (key === 'd') { dest = navTo('/'); }
      else if (key === 'b') { dest = navTo('/my/board'); }
      else if (key === 's') { dest = navTo('/settings'); }
      else if (key === 'i') { dest = tabTo('/issues'); }
      else if (key === 'k') { dest = tabTo('/board'); }
      if (dest) { ev.preventDefault(); }
      return;
    }
    if (key === 'g') { armG(); return; }
    if (key === 'j') { if (moveFocus(1)) { ev.preventDefault(); } return; }
    if (key === 'k') { if (moveFocus(-1)) { ev.preventDefault(); } return; }
    if (key === 'Enter') { if (openFocused()) { ev.preventDefault(); } return; }
    if (key === 'u') { if (backToList()) { ev.preventDefault(); } return; }
  });

  var closeBtn = document.getElementById('kbd-help-close');
  if (closeBtn) {
    closeBtn.addEventListener('click', function () { setHelp(false); });
  }
  if (help) {
    help.addEventListener('click', function (ev) {
      if (ev.target === help) { setHelp(false); }
    });
  }
})();
"##;

pub const APP_CSS: &str = r##"/* Okuninushi — GitLab DESIGN.md token-based design. */

:root{
  /* Canonical tokens from the GitLab DESIGN.md reference. */
  --gitlab-orange:#FC6D26;
  --gitlab-aubergine:#554488;
  --gitlab-black:#171321;
  --gitlab-white:#FFFFFF;
  --gitlab-surface:#F8F5FF;
  --gitlab-ink:#1F1F2D;
  --gitlab-muted:#667085;
  --gitlab-border:#E4DFF1;
  /* App-level aliases (themes override these). */
  --ink:var(--gitlab-ink);
  --text:#1F1F2D;
  --muted:var(--gitlab-muted);
  --faint:#98A0AE;
  --border:var(--gitlab-border);
  --border-strong:#C6BBE3;
  --surface:var(--gitlab-surface);
  --hover:#EFE9FB;
  --accent:var(--gitlab-orange);
  --accent-dark:#E05A1B;
  --brand:var(--gitlab-aubergine);
  --header-bg:var(--gitlab-black);
  --red:#B3261E;
  --green:#0A7A2F;
  --mono:"JetBrains Mono","SF Mono",Menlo,Consolas,monospace;
  --sans:"GitLab Sans","Inter",system-ui,-apple-system,BlinkMacSystemFont,
    "Segoe UI",Roboto,"Helvetica Neue",Arial,"Hiragino Kaku Gothic ProN",
    "Hiragino Sans","Noto Sans JP",Meiryo,sans-serif;
}

*{box-sizing:border-box}
html{-webkit-text-size-adjust:100%}
body{
  margin:0;
  font-family:var(--sans);
  font-size:14px;line-height:1.55;color:var(--text);background:#fff;
}
a{color:var(--brand);text-decoration:none}
a:hover{text-decoration:underline}
h1{font-size:22px;font-weight:700;color:var(--ink);margin:2px 0 16px;line-height:1.3}
h2{font-size:17px;font-weight:700;color:var(--ink);margin:26px 0 10px;
   padding-bottom:6px;border-bottom:1px solid var(--border)}
h3{font-size:15px;font-weight:600;color:var(--ink);margin:20px 0 8px}
p{margin:0 0 10px}
ul,ol{margin:0 0 10px;padding-left:1.6em}
li{margin:2px 0}
hr{border:none;border-top:1px solid var(--border);margin:16px 0}
small{color:var(--muted)}
code{font-family:var(--mono);font-size:.92em;background:#F0EBFA;
  padding:.1em .35em;border-radius:3px}
pre{background:var(--surface);border:1px solid var(--border);border-radius:6px;
  padding:12px 14px;overflow-x:auto;font-family:var(--mono);font-size:12.5px;line-height:1.5}
pre code{background:none;padding:0}
blockquote{margin:0 0 10px;padding:4px 12px;border-left:3px solid var(--border);
  color:var(--muted)}
img{max-width:100%}
mark{background:#FFE3C2;padding:0 .1em}

/* Skip link (accessibility): the first tab stop for keyboard
   users, invisible until focused, then pinned over the header. */
.skip-link{
  position:absolute;left:12px;top:-60px;z-index:40;
  background:var(--header-bg);color:#fff;padding:8px 14px;border-radius:0 0 8px 8px;
}
.skip-link:focus{top:0;color:#fff}

/* ---------- top header ---------- */
.topbar{
  position:sticky;top:0;z-index:20;height:48px;
  display:flex;align-items:center;gap:16px;padding:0 16px;
  background:var(--header-bg);color:#fff;
}
.brand{
  color:#fff;font-size:17px;font-weight:700;letter-spacing:.01em;
  display:flex;align-items:center;gap:9px;white-space:nowrap;
}
.brand:hover{text-decoration:none;color:#fff}
.brand::before{content:"";width:11px;height:11px;border-radius:3px;
  background:var(--accent);flex:0 0 auto}
.topbar-right{margin-left:auto;display:flex;align-items:center;gap:14px;font-size:13px}
.topbar-right a{color:#D8D2EE}
.topbar-right a:hover{color:#fff;text-decoration:none}
.topbar .user-name{color:#fff;font-weight:600}
.topbar button{
  background:transparent;border:1px solid rgba(255,255,255,.4);color:#fff;
  border-radius:999px;padding:4px 11px;font-size:13px;cursor:pointer;
}
.topbar button:hover{background:rgba(255,255,255,.14);border-color:rgba(255,255,255,.6)}
/* Hamburger toggle (GitLab Super Sidebar pattern). Overrides the
   generic topbar button pill: a quiet square hit area, white icon,
   so it reads as chrome rather than as an action button. */
.topbar .nav-toggle{
  display:inline-flex;align-items:center;justify-content:center;
  width:40px;height:40px;flex:0 0 auto;margin-left:-8px;padding:0;
  background:transparent;border:1px solid transparent;border-radius:8px;color:#fff;
}
.topbar .nav-toggle:hover{background:rgba(255,255,255,.14);border-color:transparent}

/* ---------- shell: sidebar + content ---------- */
.shell{display:flex;align-items:stretch;min-height:calc(100vh - 48px)}
.sidebar{
  flex:0 0 218px;background:var(--surface);border-right:1px solid var(--border);
  padding:14px 8px 24px;
}
.sidebar nav a{
  display:block;padding:6px 10px;margin:1px 0;border-radius:6px;
  color:var(--text);font-size:14px;
}
.sidebar nav a:hover{background:var(--hover);text-decoration:none}
.side-sep{border:none;border-top:1px solid var(--border);margin:12px 4px}
/* Global menu: the dropdown panel under the header, opened from
   the hamburger toggle. It uses the dark header palette so it
   reads as part of the topbar, with the shared variables for its
   surfaces and accents so themes follow. */
.global-menu{
  position:fixed;top:52px;left:12px;z-index:50;
  min-width:240px;max-width:min(320px,calc(100vw - 24px));
  background:var(--header-bg);color:#fff;
  border:1px solid rgba(255,255,255,.18);border-radius:12px;
  padding:10px 8px 12px;box-shadow:0 12px 32px rgba(23,19,33,.35);
}
.global-menu[hidden]{display:none}
.global-menu nav a{
  display:block;padding:6px 10px;margin:1px 0;border-radius:6px;
  color:#D8D2EE;font-size:14px;
}
.global-menu nav a:hover{background:rgba(255,255,255,.14);color:#fff;text-decoration:none}
.global-user{padding:2px 10px 8px}
.global-user-name{display:block;font-weight:600;color:#fff}
.global-sep{border:none;border-top:1px solid rgba(255,255,255,.22);margin:10px 4px}
.global-menu form{margin:2px 10px 0}
.global-menu button{
  background:transparent;border:1px solid rgba(255,255,255,.4);color:#fff;
  border-radius:999px;padding:4px 11px;font-size:13px;cursor:pointer;
}
.global-menu button:hover{background:rgba(255,255,255,.14);border-color:rgba(255,255,255,.6)}
/* Project sidebar navigation: the vertical counterpart of the
   project tab bar. Items reuse the sidebar link shape; the
   current section is emphasised with the hover surface, a
   heavier weight and an accent bar. */
.sidebar nav a.active,.sidebar .pnav a.active{
  background:var(--hover);color:var(--ink);font-weight:600;
  box-shadow:inset 3px 0 0 var(--accent);
}
.pnav-head{padding:2px 10px 10px}
.pnav-head a{
  display:block;color:var(--ink);font-weight:700;font-size:15px;
  overflow-wrap:anywhere;
}
.pnav-head a:hover{color:var(--brand);text-decoration:none}
.content{flex:1;min-width:0;padding:20px 24px 56px}

/* ---------- tables ---------- */
/* Tabular figures everywhere in tables, so numeric columns
   (hours, counts, dates) keep their digits aligned. */
table{border-collapse:collapse;width:100%;margin:10px 0 16px;font-size:14px;
  font-variant-numeric:tabular-nums}
/* Purely numeric cells align right, heads included. */
th.num,td.num{text-align:right}
th{
  background:var(--surface);text-align:left;font-weight:600;color:var(--text);
  border:1px solid var(--border);padding:7px 10px;white-space:nowrap;
}
td{border:1px solid var(--border);padding:7px 10px;vertical-align:top}
/* Markdown (GFM) tables: column alignment from the delimiter row
   (`:---`, `:---:`, `---:`). Colours come from the shared table
   rules above, so bundled themes follow automatically. */
table.md-table th.ta-left,table.md-table td.ta-left{text-align:left}
table.md-table th.ta-center,table.md-table td.ta-center{text-align:center}
table.md-table th.ta-right,table.md-table td.ta-right{text-align:right}
table tr:hover td{background:#FBF9FF}
/* Wide tables scroll inside their own box (GitHub-style containment)
   instead of pushing the whole page sideways on narrow screens. */
.tbl-wrap{overflow-x:auto;-webkit-overflow-scrolling:touch;margin:10px 0 16px}
.tbl-wrap>table{margin:0}
/* Dense list tables (Redmine-style scanning): zebra rows, tighter
   padding, a slightly stronger subject column. */
table.list td{padding:6px 10px}
table.list tr:nth-child(even) td{background:#FCFAFF}
table.list tr:hover td{background:#F5F0FD}
table.list td.subject a{font-weight:500}
table.list tr.closed td.subject a{
  color:var(--muted);text-decoration:line-through;
}
/* Attribute grid on detail pages (Redmine attributes table /
   Pajamas attribute list): muted labels, hairline row rules only. */
table.attrs th{
  background:none;color:var(--muted);font-weight:600;width:16%;
  border:none;border-bottom:1px solid var(--border);
}
table.attrs td{width:34%;border:none;border-bottom:1px solid var(--border)}
table.attrs tr:hover td{background:none}
/* Progress as a bar plus a percentage (Redmine progress_bar). */
.pbar{
  display:inline-block;width:80px;height:8px;border-radius:999px;
  background:var(--hover);border:1px solid var(--border);
  vertical-align:middle;margin-right:8px;overflow:hidden;
}
.pfill{display:block;height:100%;background:var(--brand)}
/* History entries: separated blocks with a left rule (Redmine
   history section, kept apart from the description). */
.journal{
  border-left:3px solid var(--border);padding:2px 0 2px 14px;
  margin:0 0 18px;
}
.journal>p:first-child{margin-bottom:4px}
/* Empty states (Primer Blankslate): centered, framed, roomy. The
   text itself comes from the existing locale strings. */
.blankslate{
  text-align:center;color:var(--muted);
  border:1px dashed var(--border-strong);border-radius:16px;
  background:var(--surface);padding:36px 20px;margin:16px 0;
}
.blankslate p{margin:0}
.blankslate pre{text-align:left;margin:16px auto 0;max-width:560px}
/* Project stats strip: the project's headline numbers
   in one row of blocks, each linking to the list it summarizes
   (GitLab project-overview stats / Redmine summary-box pattern).
   Colors come from the variables only, so themes follow. */
.stats{display:flex;flex-wrap:wrap;gap:10px;margin:16px 0 6px}
.stat{
  display:flex;flex-direction:column;gap:2px;min-width:104px;
  padding:10px 14px;border:1px solid var(--border);border-radius:12px;
  background:var(--surface);color:var(--text);
}
a.stat:hover{border-color:var(--border-strong);text-decoration:none}
.stat-num{
  font-size:20px;font-weight:700;color:var(--ink);line-height:1.25;
  font-variant-numeric:tabular-nums;
}
.stat-label{font-size:12px;color:var(--muted)}
/* Empty row inside a list table (branches / pull requests). */
td.empty-cell{text-align:center;color:var(--muted);padding:18px 10px}
/* Breadcrumb trail (Pajamas Breadcrumb / Primer Breadcrumbs):
   a nav landmark over an ordered list, placed at the top of the
   content on every page. The "/" separator is drawn by CSS, the
   current page keeps the body text color at a heavier weight,
   and non-last items truncate instead of pushing the layout. */
.crumbs{margin:0 0 14px;font-size:13px}
.crumbs ol{
  display:flex;flex-wrap:wrap;align-items:center;gap:4px 8px;
  list-style:none;margin:0;padding:0;
}
.crumbs li{display:flex;align-items:center;gap:8px;min-width:0}
.crumbs li+li::before{content:"/";color:var(--faint)}
.crumbs a{color:var(--muted)}
.crumbs a:hover{color:var(--brand)}
.crumbs li:not(:last-child) a{
  max-width:180px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;
}
.crumbs a[aria-current="page"]{color:var(--text);font-weight:600}
.crumbs a[aria-current="page"]:hover{color:var(--text);text-decoration:none}

/* ---------- buttons & forms ---------- */
button,input[type="submit"]{
  font:inherit;font-size:14px;color:var(--ink);background:#fff;
  border:1px solid var(--border);border-radius:999px;
  padding:5px 14px;cursor:pointer;line-height:1.45;
}
button:hover,input[type="submit"]:hover{background:var(--surface)}
.btn-primary{
  background:var(--accent);border-color:var(--accent);color:#fff;font-weight:700;
  padding:6px 18px;
}
.btn-primary:hover{background:var(--accent-dark);border-color:var(--accent-dark)}
.btn-danger{color:var(--red);border-color:#EFC0B4}
.btn-danger:hover{background:#FDF0EC}
.inline-form{display:inline}
/* Repository branch switcher (GitHub pattern): a compact GET form
   in the repo header. With JavaScript the select submits on change
   (nav.js), so the button is only the no-JS fallback and is hidden
   once scripts run. */
.branch-switch{display:flex;align-items:center;gap:8px;margin:0 0 10px}
.branch-switch label{display:inline-flex;align-items:center;gap:6px;font-weight:600}
body.js-nav .branch-switch button{display:none}
/* A row of related actions (Pajamas button group): the forms
   themselves are the flex items, so a primary action and its
   secondary can share one line instead of stacking. */
.btn-row{display:flex;flex-wrap:wrap;gap:8px;align-items:flex-end;margin:10px 0}
.btn-row form{margin:0}
.btn-row p{margin:0}
/* Disabled controls must look unusable, not just be unfocusable
   (Pajamas forms / accessibility pass). */
button:disabled,input:disabled,select:disabled,textarea:disabled{
  opacity:.55;cursor:not-allowed;
}
button:disabled:hover,input[type="submit"]:disabled:hover{background:#fff}
select:disabled{background:var(--surface);color:var(--muted)}
/* The "(optional)" suffix on a label (Pajamas forms: fields are
   required by default, optional ones are marked). */
.opt{color:var(--muted);font-weight:400;font-size:.92em}
input,select,textarea{
  font:inherit;font-size:14px;color:var(--text);background:#fff;
  border:1px solid var(--border-strong);border-radius:6px;
  padding:5px 8px;line-height:1.45;
}
input:focus,select:focus,textarea:focus{
  outline:none;border-color:var(--accent);
  box-shadow:0 0 0 3px rgba(252,109,38,.22);
}
textarea{width:100%;min-height:7em}
label{color:var(--text)}
fieldset{border:1px solid var(--border);border-radius:16px;margin:0 0 16px;padding:12px 16px}
legend{font-weight:600;padding:0 6px;color:var(--ink)}

/* ---------- messages ---------- */
.err{color:var(--red)}
p.err{
  background:#FDECEA;border:1px solid #F2C1B6;border-radius:6px;
  padding:9px 12px;color:var(--red);
}
/* Success notice band (Redmine flash.notice): the positive twin
   of p.err, for results rendered on the page itself (a freshly
   issued token, for example). */
.notice{
  background:#E7F6EC;border:1px solid #A9D6B5;border-radius:6px;
  padding:9px 12px;margin:10px 0;
}
.notice p{margin:0 0 6px}
.notice p:last-child{margin-bottom:0}
/* Error summary (Redmine #errorExplanation pattern): when a form
   is re-rendered after validation fails, every error is listed in
   this box at the top of the form, each field error linking to its
   control. Same colors as p.err so the two read as one family. */
.error-summary{
  background:#FDECEA;border:1px solid #F2C1B6;border-radius:6px;
  padding:9px 12px;margin:10px 0;color:var(--red);
}
.error-summary p{margin:0 0 6px;font-weight:600}
.error-summary ul{margin:0;padding-left:20px}
.error-summary a{color:var(--red);text-decoration:underline}
/* Inline per-field validation message (Pajamas: the message sits
   directly under the control it belongs to). */
.field-error{display:block;color:var(--red);font-size:13px;margin-top:3px}
.add{color:var(--green)}
.del{color:var(--red)}
.missing{color:var(--red)}

/* ---------- badges (status / priority) ---------- */
/* Primer-style labels: a pill with a defining border, not just a tint. */
.badge{
  display:inline-block;padding:1px 9px;border-radius:999px;
  font-size:12px;font-weight:500;line-height:1.65;white-space:nowrap;
  background:var(--hover);color:var(--text);border:1px solid var(--border-strong);
}
.badge.st-open{background:#EAE4F8;color:var(--brand);border-color:#C9BCE8}
.badge.st-closed{background:#E9E9EF;color:#55565F;border-color:#C9C9D4}
/* CI pipeline/job statuses: the same label shape, with
   the state colors drawn from the existing green/red/accent tokens. */
.badge.ci-success{background:#E2F2E6;color:var(--green);border-color:#A9D6B5}
.badge.ci-failed{background:#FBE7E3;color:var(--red);border-color:#EFB4A4}
.badge.ci-running{background:#FDE8DC;color:#B34A12;border-color:#F5C6A8}
.badge.ci-pending{background:var(--hover);color:var(--muted)}
.badge.ci-muted{background:#E9E9EF;color:#55565F;border-color:#C9C9D4}
.badge.draft{background:#FDEBD3;color:#8A5300;border-color:#EBCB96}
/* Pre-release marker: the CI-running orange family, so a
   pre-release reads as "not final" next to the draft badge. */
.badge.prerelease{background:#FDE8DC;color:#B34A12;border-color:#F5C6A8}
/* AI worker accounts: marks a name as belonging to an
   AI user wherever a user record is the actor. Brand-tinted like
   the open-status badge, with a stronger weight to stand out. */
.badge.ai{background:#EAE4F8;color:var(--brand);border-color:#C9BCE8;font-weight:600}
/* Notification center: unread rows are tinted with the
   brand color so they read as "new" at a glance; the open action
   is a button that looks like a link. The per-file diff counts
   reuse the add/del greens and reds. */
tr.notif-unread td{background:color-mix(in srgb, var(--brand) 7%, transparent)}
.notif-body{color:var(--muted);font-size:13px;margin-top:2px}
button.link-button{background:none;border:none;padding:0;color:var(--accent);
  font:inherit;font-weight:600;cursor:pointer;text-align:left}
.diff-add{color:var(--green);font-weight:600}
.diff-del{color:var(--red);font-weight:600}
.line-comment-link{text-decoration:none;opacity:.45}
.line-comment-link:hover{opacity:1}
.badge.pri-4{background:#FDE3DC;color:#A32708;font-weight:600;border-color:#EFB4A4}
.badge.pri-3{background:#FDEBD3;color:#8A5300;border-color:#EBCB96}
.badge.pri-2{background:var(--hover);color:var(--text)}
.badge.pri-1{background:#F4F2FA;color:var(--faint)}
/* Counter pill next to a heading or column title (Primer CounterLabel). */
.kb-count{
  display:inline-block;min-width:22px;text-align:center;
  padding:0 7px;border-radius:999px;border:1px solid var(--border-strong);
  background:var(--hover);font-size:12px;font-weight:600;line-height:1.7;
}

/* ---------- filter bars (GitLab filter pattern) ---------- */
.filters{
  display:flex;flex-wrap:wrap;align-items:flex-start;gap:8px 14px;
  background:var(--surface);border:1px solid var(--border);
  border-radius:16px;padding:8px 12px;margin:10px 0 14px;
}
.filters label{display:inline-flex;align-items:flex-start;gap:6px;padding-top:2px}

/* ---------- runner project-scope picker (wired by /assets/scope.js) ---------- */
/* A filterable checkbox grid for the admin runners page: the
   tools row (filter / select-all / clear-all / selected count)
   stays inert without JS, the grid itself is a plain form. All
   colors go through the shared tokens so themes follow. */
.scope-box{margin-top:6px}
.scope-tools{
  display:flex;flex-wrap:wrap;align-items:center;gap:6px 10px;margin-bottom:8px;
}
.scope-filter{min-width:180px;flex:0 1 240px}
.scope-count{color:var(--muted);font-size:12.5px}
.scope-grid{
  display:grid;grid-template-columns:repeat(auto-fill,minmax(160px,1fr));
  gap:6px;max-height:264px;overflow-y:auto;
  border:1px solid var(--border);border-radius:6px;padding:8px;
  background:var(--surface);
}
.scope-grid label{
  display:flex;align-items:center;gap:6px;margin:0;padding:4px 8px;
  border:1px solid var(--border);border-radius:6px;
  font-family:var(--mono);font-size:12.5px;overflow-wrap:anywhere;cursor:pointer;
}
.scope-grid label:hover{background:var(--hover)}
.scope-grid input{margin:0}
/* Recent-jobs sub-row on the admin runners page. */
tr.runner-jobs>td{background:var(--surface)}
tr.runner-jobs table.list{margin-top:6px}

/* ---------- vertical forms (Pajamas form groups) ---------- */
/* Label above the field, fields on an 8/16px spacing rhythm. */
.vform p{margin:0 0 14px}
.vform label{font-weight:600}
.vform input[name="subject"],.vform textarea{width:100%;margin-top:4px}
.vform select,.vform input{margin-top:4px}

/* Visible keyboard focus (Primer / Pajamas accessibility). */
a:focus-visible,button:focus-visible,summary:focus-visible,
input:focus-visible,select:focus-visible,textarea:focus-visible{
  outline:2px solid var(--accent);outline-offset:2px;
}

/* ---------- kanban board (classes also used by /assets/kanban.js) ---------- */
.kb-board{display:flex;gap:12px;overflow-x:auto;align-items:flex-start;padding-bottom:16px}
.kb-col{
  flex:1 0 232px;background:var(--surface);border:1px solid var(--border);
  border-radius:16px;padding:10px;min-height:160px;
}
.kb-col.kb-over{outline:2px solid var(--accent);outline-offset:-2px;background:#FDF1E8}
.kb-col.kb-warn{border-color:#DD2B0E;background:#FDF0EC}
.kb-col-head{font-weight:600;color:var(--ink);margin-bottom:8px}
.kb-cards{min-height:60px}
.kb-card{
  background:#fff;border:1px solid var(--border);border-radius:12px;
  padding:8px 10px;margin-bottom:8px;cursor:grab;
  box-shadow:0 1px 3px rgba(23,19,33,.08);
}
.kb-card:hover{border-color:var(--accent)}
.kb-card .kb-meta{font-size:12px;color:var(--muted)}
.kb-over-label{display:none;color:var(--red);font-weight:600}
.kb-warn .kb-over-label{display:inline}

/* ---------- gantt chart ---------- */
.gt-wrap{overflow-x:auto;border:1px solid var(--border);border-radius:16px}
.gt-row{display:flex;align-items:stretch;border-top:1px solid var(--border);min-height:24px}
.gt-row.gt-head{border-top:none;background:var(--surface);font-size:12px}
.gt-label{
  flex:0 0 280px;padding:.15rem .5rem;white-space:nowrap;overflow:hidden;
  text-overflow:ellipsis;border-right:1px solid var(--border);
}
.gt-head .gt-label{font-weight:600}
.gt-chart{position:relative;flex:0 0 auto}
.gt-months{position:relative;height:1.5em}
.gt-month{
  position:absolute;top:0;height:1.5em;border-left:1px solid var(--border-strong);
  padding-left:.3rem;overflow:hidden;white-space:nowrap;
}
.gt-weeks{position:relative;height:1.3em;color:var(--faint)}
.gt-week{
  position:absolute;top:0;height:1.3em;border-left:1px dotted var(--border);
  padding-left:.2rem;overflow:hidden;white-space:nowrap;
}
.gt-bar{
  position:absolute;top:5px;height:13px;background:#DCD2F2;
  border:1px solid #A894DB;border-radius:3px;overflow:hidden;
}
.gt-fill{height:100%;background:var(--brand)}
.gt-bar.gt-parent{top:7px;height:9px;background:#A8A8A8;border-color:#666}
.gt-bar.gt-parent .gt-fill{background:#444}
.gt-bar.gt-closed{background:#D5D5D5;border-color:#AAA}
.gt-bar.gt-closed .gt-fill{background:#888}
.gt-bar.gt-over{border:2px solid var(--red)}
.gt-today{position:absolute;top:0;bottom:0;width:2px;background:var(--red);opacity:.55}
.gt-nav{margin:.6rem 0}
.gt-meta{font-size:12px;color:var(--muted)}

/* ---------- pull requests / diffs ---------- */
table.diff{border-collapse:collapse;width:100%;font-family:var(--mono);font-size:12.5px;margin:0}
table.diff td{border:none;padding:0 .4rem;white-space:pre;vertical-align:top}
table.diff tr:hover td{background:transparent}
table.diff td.ln{
  color:var(--faint);text-align:right;user-select:none;width:3em;
  border-right:1px solid var(--border);padding-right:.7rem;
}
table.diff td.code{width:100%}
/* Sign gutter, the GitHub diff convention: the +/- marker sits in a
   fixed-width gutter cell span so code starts at a uniform offset. */
table.diff td.code .sign{
  display:inline-block;width:1.3em;user-select:none;font-weight:600;
}
table.diff tr.add td.code .sign{color:var(--green)}
table.diff tr.del td.code .sign{color:var(--red)}
table.diff tr.add{background:#E7F6EC}
table.diff tr.del{background:#FDECEA}
table.diff tr.pr-lc td{
  background:#FFFBEB;white-space:normal;
  font-family:var(--sans);font-size:13px;
}
.pr-file{
  border:1px solid var(--border);border-radius:22px;margin-bottom:16px;overflow:hidden;
  box-shadow:0 12px 24px rgba(23,19,33,.07);
}
.pr-file-head{
  background:var(--surface);padding:6px 10px;
  border-bottom:1px solid var(--border);
  font-family:var(--mono);font-size:13px;
}
summary.pr-file-head{cursor:pointer}
.pr-badge{
  display:inline-block;border:1px solid var(--border-strong);border-radius:999px;
  padding:1px 9px;font-size:12px;background:#fff;color:var(--text);
}
/* The merge area as one framed box (GitHub merge box): the
   method choice, the primary merge action and the close action
   read as a single decision point, apart from the conversation. */
.merge-box{
  border:1px solid var(--border);border-radius:16px;background:var(--surface);
  padding:4px 16px 12px;margin:16px 0;
}
.merge-box h2{border-bottom:none;margin-top:12px}
/* Irreversible operations live in their own red-framed section
   (GitHub's danger zone), separated from ordinary settings. */
.danger-zone{
  border:1px solid #EFC0B4;border-radius:16px;background:#FFF9F7;
  padding:4px 16px 14px;margin:16px 0;
}
.danger-zone h2{border-bottom:none;margin-top:12px}

/* ---------- per-screen patterns ---------- */
/* Status filter as an underline tab bar (Primer UnderlineNav /
   GitLab tabs): the current state is bold with an accent underline,
   the rest are plain links on a shared baseline rule. */
.tabs{
  display:flex;gap:4px;flex-wrap:wrap;
  border-bottom:1px solid var(--border);margin:10px 0 14px;
}
.tabs a{
  padding:6px 12px;color:var(--muted);text-decoration:none;
  border-bottom:2px solid transparent;margin-bottom:-1px;
}
.tabs a:hover{color:var(--ink)}
.tabs a.active{color:var(--ink);font-weight:600;border-bottom-color:var(--accent)}
/* Repository navigation: an underline-tab row, one row per
   repository page under the repository header. The row scrolls
   sideways inside its own strip on narrow screens instead of
   wrapping. */
.repo-nav{
  display:flex;gap:4px;flex-wrap:nowrap;overflow-x:auto;
  border-bottom:1px solid var(--border);margin:0 0 16px;
  scrollbar-width:thin;
}
.repo-nav a{
  display:inline-flex;align-items:center;gap:7px;flex-shrink:0;
  padding:7px 12px;color:var(--muted);text-decoration:none;
  border-bottom:2px solid transparent;margin-bottom:-1px;
  white-space:nowrap;
}
.repo-nav a:hover{color:var(--ink);text-decoration:none}
.repo-nav a.active{color:var(--ink);font-weight:600;border-bottom-color:var(--accent)}
/* Clone popover (GitHub pattern): a button in the repository
   header opening a dropdown panel with the HTTPS / SSH clone
   URLs, tab switching and a copy button. */
.clone-box{position:relative;display:inline-block;margin:0 0 12px}
.clone-panel{
  position:absolute;top:calc(100% + 6px);left:0;z-index:30;
  width:min(440px,calc(100vw - 32px));
  background:#fff;border:1px solid var(--border);border-radius:12px;
  box-shadow:0 12px 32px rgba(23,19,33,.18);padding:12px;
}
.clone-panel[hidden]{display:none}
.clone-tabs{
  display:flex;gap:4px;margin:0 0 10px;
  border-bottom:1px solid var(--border);
}
.clone-tabs button{
  border:1px solid transparent;border-bottom:none;border-radius:8px 8px 0 0;
  background:transparent;color:var(--muted);padding:5px 14px;margin-bottom:-1px;
}
.clone-tabs button:hover{background:var(--surface);color:var(--ink)}
.clone-tabs button.active{
  color:var(--ink);font-weight:600;background:var(--surface);
  border-color:var(--border);border-bottom:2px solid var(--accent);
}
.clone-row{display:flex;gap:8px;align-items:center}
.clone-url{
  flex:1;min-width:0;font-family:var(--mono);font-size:12.5px;
}
.clone-copy{flex:0 0 auto;white-space:nowrap}
/* README rendering under the root tree listing: a framed box
   with the file name as its header bar, in the file-box family. */
.readme{
  border:1px solid var(--border);border-radius:16px;overflow:hidden;margin:16px 0;
}
.readme-title{
  background:var(--surface);padding:8px 14px;margin:0;
  border-bottom:1px solid var(--border);font-size:15px;font-weight:600;
}
.readme-body{padding:6px 16px 12px}
.readme-body img{max-width:100%}
/* Sign-in / registration as one narrow centered card (GitLab
   sign-in, Primer auth form): the form is the whole page's job, so
   it gets a framed card instead of the full content column. */
.auth-card{
  max-width:400px;margin:32px auto;background:#fff;
  border:1px solid var(--border);border-radius:22px;
  box-shadow:0 12px 24px rgba(23,19,33,.07);padding:24px 28px 12px;
}
.auth-card h1{margin-top:0}
.auth-card input{width:100%}
/* File view box (GitHub blob): a header bar with the file name and
   its size/line meta over the numbered content. */
.file-box{
  border:1px solid var(--border);border-radius:16px;overflow:hidden;margin:12px 0;
}
.file-head{
  background:var(--surface);padding:6px 10px;
  border-bottom:1px solid var(--border);font-size:13px;
  display:flex;gap:12px;align-items:baseline;flex-wrap:wrap;
}
.file-meta{color:var(--muted);font-size:12px}
.file-note{padding:0 10px}
.file-scroll{overflow-x:auto}
/* Blob / blame actions in the file head (Raw, Download, Blame,
   copy) and the GitHub-style code browsing additions. Colours
   ride the shared palette tokens, so bundled themes follow. */
:root{
  --tok-kw:var(--brand);
  --tok-str:var(--green);
  --tok-com:var(--faint);
  --tok-num:var(--accent-dark);
}
.file-actions{margin-left:auto;display:inline-flex;gap:12px;align-items:center;flex:0 0 auto}
.file-actions button{background:none;border:none;color:var(--brand);cursor:pointer;
  font:inherit;padding:0}
.file-actions button:hover{text-decoration:underline}
.tok-kw{color:var(--tok-kw);font-weight:600}
.tok-str{color:var(--tok-str)}
.tok-com{color:var(--tok-com);font-style:italic}
.tok-num{color:var(--tok-num)}
td.ln a{color:inherit;text-decoration:none}
td.ln a:hover{text-decoration:underline}
table.diff tr:target td{background:var(--hover)}
.commit-bar{display:flex;gap:10px;align-items:baseline;background:var(--surface);
  border:1px solid var(--border);border-radius:6px;padding:8px 12px;margin:0 0 10px}
.commit-bar .commit-author{font-weight:600;flex:0 0 auto}
.commit-bar .commit-subject{overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.commit-bar .commit-right{margin-left:auto;flex:0 0 auto}
table.tree-list td.tree-msg{color:var(--muted);max-width:420px;overflow:hidden;
  text-overflow:ellipsis;white-space:nowrap}
table.tree-list td.tree-time{color:var(--muted);text-align:right;white-space:nowrap}
td.blame-meta{color:var(--muted);white-space:nowrap;border-right:1px solid var(--border);
  padding-right:10px;font-size:12px}
.blame-author{font-weight:600;color:var(--text)}
.brand-icon{height:24px;width:24px;vertical-align:-6px;margin-right:8px;border-radius:5px}
/* Project settings (GitHub/GitLab pattern): a section
   navigation on the left, settings grouped into cards on the
   right. Grouping is carried by spacing (24px between cards,
   the section gap inside stays the global rhythm) and the card
   border, not by extra rules; colours stay on the shared
   tokens so bundled themes follow. */
.settings-layout{display:grid;grid-template-columns:200px minmax(0,1fr);
  gap:24px;align-items:start}
.settings-nav{position:sticky;top:16px;display:flex;flex-direction:column;gap:2px}
.settings-nav a{padding:7px 10px;border-radius:6px;color:var(--text);text-decoration:none}
.settings-nav a:hover{background:var(--hover);text-decoration:none}
.settings-nav a.active{background:var(--surface);font-weight:600}
.settings-main{min-width:0}
.settings-card{border:1px solid var(--border);border-radius:12px;
  padding:2px 24px 14px;margin:0 0 24px;scroll-margin-top:16px}
.settings-card h2:first-child{margin-top:12px}
@media (max-width:860px){
  .settings-layout{grid-template-columns:minmax(0,1fr)}
  .settings-nav{position:static;flex-direction:row;flex-wrap:wrap}
}
/* A long path in the blob header wraps inside the flex bar
   instead of pushing the meta (or the page) sideways. */
.file-head code{overflow-wrap:anywhere;min-width:0}
/* Repository tree table: long file names (Japanese names are
   wide, and space-containing names cannot break on their own)
   wrap inside the cell instead of overflowing the page. */
table.tree-list{max-width:100%}
table.tree-list td{overflow-wrap:anywhere}
/* Repository tree icons: inline SVG in the text color family,
   replacing emoji so the tree matches the rest of the UI language. */
.tree-icon{vertical-align:-3px;margin-right:4px;color:var(--faint)}
.tree-icon.dir{color:var(--brand)}
/* Search results: one block per hit, the kind as a text badge
   (not an emoji), the snippet de-emphasized under the title. */
.result{margin:0 0 14px}
.result-snippet{color:var(--muted)}
/* Dashboard description cell: keep long descriptions from
   stretching the project table. */
td.desc-cell{max-width:420px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
/* Wiki index tree: version/date meta reads as metadata, not as
   part of the page title. */
.tree-meta{color:var(--muted);font-size:12px;margin-left:6px}
/* Warning band (Pajamas warning alert): amber, for "this is an
   old version" style notices that are not errors. */
.warn{
  background:#FDF3E0;border:1px solid #EBCB96;border-radius:6px;
  padding:8px 12px;color:#8A5300;
}

/* ---------- timesheet ---------- */
/* Day-column colouring in the shape of redmine_work_time's monthly
   table, expressed with the design tokens (translucent tints, so
   themes that redefine the tokens re-tint automatically): Sundays
   red-tinted, Saturdays brand-tinted, holidays accent-tinted (a
   holiday wins over the weekend tint), today green-tinted. The
   weekday header row is quieter than the day-number row. */
table.sheet th.wday{font-weight:400;font-size:11px;color:var(--muted)}
table.sheet th.sun,table.sheet td.sun{
  background:color-mix(in srgb,var(--red) 9%,transparent)}
table.sheet th.sat,table.sheet td.sat{
  background:color-mix(in srgb,var(--brand) 10%,transparent)}
table.sheet th.hol,table.sheet td.hol{
  background:color-mix(in srgb,var(--accent) 14%,transparent)}
table.sheet th.today,table.sheet td.today{
  background:color-mix(in srgb,var(--green) 13%,transparent)}
table.sheet th.hol.today,table.sheet td.hol.today{
  background:color-mix(in srgb,var(--accent) 14%,transparent);
  box-shadow:inset 0 0 0 2px color-mix(in srgb,var(--green) 45%,transparent)}
.sheet-legend{color:var(--muted)}
.sheet-legend strong{color:var(--text)}

/* ---------- responsive ---------- */
/* The sidebar stacks into a top strip early enough that phone-class
   widths (~886px) get the full width for content. */
@media (max-width:1020px){
  .shell{flex-direction:column}
  .sidebar{flex:none;border-right:none;border-bottom:1px solid var(--border);padding:8px}
  .sidebar nav a{display:inline-block;margin:2px 2px}
  .side-sep{display:none}
  .content{padding:16px 14px 40px}
  .topbar{padding:0 12px}
  .topbar .user-name{display:none}
  /* With JS, the global menu aggregates the topbar's user
     actions (its panel is the single home for them at narrow
     widths), so the topbar right side is hidden; without JS it
     stays visible and the global menu stays hidden. The sidebar
     keeps the strip layout above in both cases. */
  body.has-nav.js-nav .topbar-right{display:none}
  .global-menu{left:8px;right:8px;max-width:none}
  /* Kanban columns wrap into rows instead of overflowing sideways;
     on desktop the board keeps its single-row horizontal scroll. */
  .kb-board{flex-wrap:wrap;overflow-x:visible}
  .kb-col{flex:1 1 250px}
  /* Attribute pairs stack: each label sits above its value. */
  table.attrs th,table.attrs td{display:block;width:auto}
  table.attrs th{border-bottom:none;padding-bottom:0}
  table.attrs td{padding-top:0}
}
@media (max-width:560px){
  .kb-col{flex-basis:100%}
  .filters label{flex:1 1 140px}
  .filters select{flex:1;min-width:0}
}
/* Keyboard shortcuts: the row highlight in key-driven
   lists and the help overlay. Colors come from the design tokens
   only, so themes follow through their variable overrides. */
table.list tr.kbd-focus{outline:2px solid var(--accent);outline-offset:-2px;
  background:var(--hover)}
.kbd-help{position:fixed;inset:0;z-index:60;display:flex;
  align-items:flex-start;justify-content:center;padding:8vh 16px 16px;
  background:color-mix(in srgb,var(--gitlab-black) 45%,transparent)}
.kbd-help[hidden]{display:none}
.kbd-help-box{background:var(--surface);color:var(--text);border:1px solid var(--border);
  border-radius:8px;box-shadow:0 12px 32px rgba(23,19,33,.25);
  max-width:560px;width:100%;max-height:80vh;overflow:auto;padding:20px 22px}
.kbd-help-box h2{margin-top:0}
.kbd-help-box table{border-collapse:collapse;width:100%;margin-bottom:10px}
.kbd-help-box td{border:none;border-bottom:1px solid var(--border);
  padding:6px 8px 6px 0;vertical-align:top}
.kbd-help-box td.keys{white-space:nowrap;width:34%}
kbd{font-family:var(--mono);font-size:12px;background:var(--surface);
  border:1px solid var(--border-strong);border-bottom-width:2px;
  border-radius:4px;padding:1px 6px;white-space:nowrap}
"##;
