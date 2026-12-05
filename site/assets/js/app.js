/* ArchDesk landing page behaviour: config, language switch, mobile menu, video. No dependencies. */

/* ---- Release config: the ONE place to change the download link and version. ----
   Keep the matching hrefs in index.html in sync (they are the no-JS fallback). */
const ARCHDESK_RELEASE = {
  version: "0.2.1",
  downloadUrl: "https://github.com/JKeep1990/ArchDesk/releases/latest/download/ArchDesk.zip",
  exeUrl: "https://github.com/JKeep1990/ArchDesk/releases/latest/download/ArchDesk.exe",
  apkUrl: "https://github.com/JKeep1990/ArchDesk/releases/latest/download/ArchDesk.apk",
  releasesUrl: "https://github.com/JKeep1990/ArchDesk/releases",
  repoUrl: "https://github.com/JKeep1990/ArchDesk",
};

(function () {
  "use strict";

  const DICT = window.ARCHDESK_I18N || {};
  const LANGS = ["ru", "en"];
  const STORAGE_KEY = "archdesk.lang";
  const OG_LOCALE = { ru: "ru_RU", en: "en_US" };

  let lang = "ru";

  const $$ = (sel, root) => Array.from((root || document).querySelectorAll(sel));
  const cap = (s) => s.charAt(0).toUpperCase() + s.slice(1);

  function t(key) {
    const table = DICT[lang] || {};
    return Object.prototype.hasOwnProperty.call(table, key) ? table[key] : null;
  }

  function storedLang() {
    try {
      const v = window.localStorage.getItem(STORAGE_KEY);
      return LANGS.includes(v) ? v : null;
    } catch (e) {
      return null;
    }
  }

  function storeLang(v) {
    try {
      window.localStorage.setItem(STORAGE_KEY, v);
    } catch (e) {
      /* storage unavailable: the choice just isn't remembered */
    }
  }

  function detectLang() {
    const saved = storedLang();
    if (saved) return saved;
    const nav = (navigator.languages && navigator.languages[0]) || navigator.language || "";
    return /^ru\b|^ru-/i.test(nav) ? "ru" : "en";
  }

  /* ---- Release config -> DOM ---- */
  function applyRelease() {
    $$("a[data-download]").forEach((a) => a.setAttribute("href", ARCHDESK_RELEASE.downloadUrl));
    $$("a[data-download-exe]").forEach((a) => a.setAttribute("href", ARCHDESK_RELEASE.exeUrl));
    $$("a[data-download-apk]").forEach((a) => a.setAttribute("href", ARCHDESK_RELEASE.apkUrl));
    $$("a[data-releases]").forEach((a) => a.setAttribute("href", ARCHDESK_RELEASE.releasesUrl));
    $$("a[data-repo]").forEach((a) => a.setAttribute("href", ARCHDESK_RELEASE.repoUrl));
    $$("[data-version]").forEach((el) => (el.textContent = "v" + ARCHDESK_RELEASE.version));
  }

  /* ---- i18n ---- */
  function applyText() {
    $$("[data-i18n]").forEach((el) => {
      const v = t(el.getAttribute("data-i18n"));
      if (v !== null) el.textContent = v;
    });
    $$("[data-i18n-attr]").forEach((el) => {
      el.getAttribute("data-i18n-attr")
        .split(";")
        .forEach((pair) => {
          const i = pair.indexOf(":");
          if (i < 1) return;
          const attr = pair.slice(0, i).trim();
          const v = t(pair.slice(i + 1).trim());
          if (attr && v !== null) el.setAttribute(attr, v);
        });
    });
    const og = document.querySelector("meta[data-og-locale]");
    if (og) og.setAttribute("content", OG_LOCALE[lang]);
  }

  function applyImages() {
    const attr = "data-src-" + lang;
    $$("img[" + attr + "]").forEach((img) => {
      const src = img.getAttribute(attr);
      if (src && img.getAttribute("src") !== src) img.setAttribute("src", src);
    });
  }

  function applySwitches() {
    $$(".lang-switch button[data-lang]").forEach((b) => {
      b.setAttribute("aria-pressed", String(b.getAttribute("data-lang") === lang));
    });
    syncMenuLabel();
  }

  function setLang(next, opts) {
    if (!LANGS.includes(next)) return;
    lang = next;
    document.documentElement.setAttribute("lang", lang);
    applyText();
    applyImages();
    applySwitches();
    video.setLang(lang);
    if (opts && opts.save) storeLang(lang);
  }

  /* ---- Mobile menu ---- */
  const toggle = document.querySelector(".menu-toggle");
  const menu = document.getElementById("mobile-menu");

  function menuOpen() {
    return !!toggle && toggle.getAttribute("aria-expanded") === "true";
  }

  function syncMenuLabel() {
    if (!toggle) return;
    const v = t(menuOpen() ? "menu.close" : "menu.open");
    if (v !== null) toggle.setAttribute("aria-label", v);
    toggle.setAttribute("data-i18n-attr", "aria-label:" + (menuOpen() ? "menu.close" : "menu.open"));
  }

  function setMenu(open, focusToggle) {
    if (!toggle || !menu) return;
    toggle.setAttribute("aria-expanded", String(open));
    menu.hidden = !open;
    syncMenuLabel();
    if (open) {
      const first = menu.querySelector("a, button");
      if (first) first.focus();
    } else if (focusToggle) {
      toggle.focus();
    }
  }

  function initMenu() {
    if (!toggle || !menu) return;
    toggle.addEventListener("click", () => setMenu(!menuOpen(), false));
    menu.addEventListener("click", (e) => {
      if (e.target.closest("a")) setMenu(false, false);
    });
    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && menuOpen()) setMenu(false, true);
    });
    const mq = window.matchMedia("(min-width: 861px)");
    const onChange = () => {
      if (mq.matches && menuOpen()) setMenu(false, false);
    };
    if (mq.addEventListener) mq.addEventListener("change", onChange);
    else if (mq.addListener) mq.addListener(onChange);
  }

  /* ---- Hero video: per-language source, poster and captions; the main-window screenshot stands
     in while there is no video for the language. A big play button sits on the poster until the
     first play, then the native controls take over.
     Portrait phones get the vertical cut (data-*-<lang>-v), everything else the horizontal one;
     rotating the phone swaps them at the same moment. ---- */
  const video = (function () {
    const el = document.getElementById("promo-video");
    const soon = document.getElementById("video-soon");
    const playBtn = document.getElementById("video-play");
    const noop = { setLang() {}, init() {} };
    if (!el || !soon) return noop;

    const frame = el.closest(".video-frame");
    const source = el.querySelector("source");
    const availability = {}; /* url -> Promise<boolean> */
    const portrait = window.matchMedia ? window.matchMedia("(orientation: portrait) and (max-width: 820px)") : null;
    const trackTpl = el.querySelector("track") ? el.querySelector("track").cloneNode(false) : null;
    let token = 0;
    let curLang = null;
    let started = false;

    /* Variant key: "ru-v" on a portrait phone when that cut exists, else "ru". */
    function variant(lng) {
      const v = lng + "-v";
      return portrait && portrait.matches && el.hasAttribute("data-src-video-" + v) ? v : lng;
    }

    function showPlayer(ok) {
      el.hidden = !ok;
      soon.hidden = ok;
      if (playBtn) playBtn.hidden = !ok || started;
    }

    function markStarted() {
      started = true;
      el.controls = true;
      if (playBtn) playBtn.hidden = true;
    }

    function play() {
      if (el.hidden) return false;
      markStarted();
      el.play().catch(() => {});
      return true;
    }

    function check(url) {
      if (!availability[url]) {
        if (!window.fetch || location.protocol === "file:") {
          availability[url] = Promise.resolve(false);
        } else {
          availability[url] = fetch(url, { method: "HEAD", cache: "no-store" })
            .then((r) => {
              if (!r.ok) return false;
              const type = (r.headers.get("content-type") || "").toLowerCase();
              /* A static host that answers 200 with an HTML fallback page has no video either. */
              return !type || type.startsWith("video/") || type.startsWith("application/octet-stream");
            })
            .catch(() => false);
        }
      }
      return availability[url];
    }

    /* The vertical cut has captions burned in: it gets no track (no data-track-<lang>-v). */
    function replaceTrack(key, lng) {
      const old = el.querySelector("track");
      const src = el.getAttribute("data-track-" + key);
      if (!src) {
        if (old) old.remove();
        return;
      }
      if (old && old.getAttribute("src") === src) return;
      if (!old && !trackTpl) return;
      const fresh = (old || trackTpl).cloneNode(false);
      fresh.setAttribute("src", src);
      fresh.setAttribute("srclang", lng);
      const label = t("video.track");
      if (label !== null) fresh.setAttribute("label", label);
      if (old) old.replaceWith(fresh);
      else if (source) source.after(fresh);
      else el.prepend(fresh);
    }

    function swapSource(src) {
      if (!source || source.getAttribute("src") === src) return;
      const time = el.currentTime || 0;
      const playing = !el.paused && !el.ended;
      el.pause();
      source.setAttribute("src", src);
      if (time > 0) {
        /* Same edit in both languages: resume at the same moment. */
        el.preload = "metadata";
        el.addEventListener(
          "loadedmetadata",
          () => {
            const max = isFinite(el.duration) ? el.duration : time;
            el.currentTime = Math.min(time, max);
            if (playing) el.play().catch(() => {});
          },
          { once: true }
        );
      }
      el.load();
    }

    function apply(key, lng, my) {
      const src = el.getAttribute("data-src-video-" + key);
      const poster = el.getAttribute("data-poster-" + key);
      if (poster) el.setAttribute("poster", poster);
      replaceTrack(key, lng);

      /* Touch the media element only once the file is known to exist, so a missing
         video never triggers a media request. */
      check(src).then((ok) => {
        if (my !== token) return;
        /* No vertical cut on the server: fall back to the horizontal one. */
        if (!ok && key !== lng) return apply(lng, lng, my);
        if (ok) swapSource(src);
        else if (!el.paused) el.pause();
        if (frame) frame.classList.toggle("is-vertical", ok && key !== lng);
        showPlayer(ok);
      });
    }

    function setLang(lng) {
      curLang = lng;
      apply(variant(lng), lng, ++token);
    }

    function init() {
      const fail = () => showPlayer(false);
      el.addEventListener("error", fail);
      if (source) source.addEventListener("error", fail);
      el.addEventListener("play", markStarted);
      if (playBtn) playBtn.addEventListener("click", play);
      if (portrait) {
        const onTurn = () => {
          if (curLang) setLang(curLang);
        };
        if (portrait.addEventListener) portrait.addEventListener("change", onTurn);
        else if (portrait.addListener) portrait.addListener(onTurn);
      }
    }

    return { setLang, init };
  })();

  /* ---- Features slider: native horizontal scroll with snap (swipe works by itself);
     tabs, arrows and arrow keys move it, the scroll position drives the active state. ---- */
  function initSlider(root) {
    const track = root.querySelector(".feat-track");
    const slides = $$(".feat-slide", root);
    const tabs = $$(".feat-tab", root);
    const tabBar = root.querySelector(".feat-tabs");
    const prev = root.querySelector('.feat-arrow[data-dir="-1"]');
    const next = root.querySelector('.feat-arrow[data-dir="1"]');
    const count = root.querySelector(".feat-count");
    if (!track || !slides.length) return;
    let cur = -1;
    let frameReq = 0;
    let settleTimer = 0;
    let lastWidth = track.clientWidth;

    function go(i) {
      const n = Math.max(0, Math.min(slides.length - 1, i));
      track.scrollTo({ left: n * track.clientWidth });
    }

    /* Layout changes (height, inert) wait until the scroll has come to rest: changing the
       track's height mid-swipe makes the browser re-snap, and the slides flicker. */
    function settle() {
      settleTimer = 0;
      if (!slides[cur]) return;
      track.style.height = slides[cur].offsetHeight + "px";
      slides.forEach((s, k) => s.toggleAttribute("inert", k !== cur));
    }

    function settleSoon() {
      clearTimeout(settleTimer);
      settleTimer = setTimeout(settle, 160);
    }

    /* Tabs, counter and arrows follow the scroll right away (no layout change). */
    function mark(i) {
      if (i === cur) return;
      cur = i;
      tabs.forEach((t, k) => {
        if (k === i) t.setAttribute("aria-current", "true");
        else t.removeAttribute("aria-current");
      });
      if (count) count.textContent = i + 1 + " / " + slides.length;
      if (prev) prev.disabled = i === 0;
      if (next) next.disabled = i === slides.length - 1;
      /* Keep the active tab visible in the tab row without scrolling the page. */
      const tab = tabs[i];
      if (tab && tabBar) {
        const l = tab.offsetLeft - tabBar.offsetLeft;
        if (l < tabBar.scrollLeft || l + tab.offsetWidth > tabBar.scrollLeft + tabBar.clientWidth) {
          tabBar.scrollTo({ left: l - (tabBar.clientWidth - tab.offsetWidth) / 2, behavior: "smooth" });
        }
      }
    }

    function sync() {
      frameReq = 0;
      mark(Math.round(track.scrollLeft / Math.max(1, track.clientWidth)));
    }

    track.addEventListener("scroll", () => {
      if (!frameReq) frameReq = requestAnimationFrame(sync);
      settleSoon();
    });
    window.addEventListener("resize", () => {
      /* Phones fire resize when the address bar hides on scroll: only a real width change
         may move the track, otherwise it would yank the slider back mid-swipe. */
      if (track.clientWidth === lastWidth) return;
      lastWidth = track.clientWidth;
      track.style.scrollBehavior = "auto";
      track.scrollLeft = cur * track.clientWidth;
      track.style.scrollBehavior = "";
      settleSoon();
    });
    window.addEventListener("load", settle);
    tabs.forEach((t) => t.addEventListener("click", () => go(Number(t.getAttribute("data-slide")))));
    if (prev) prev.addEventListener("click", () => go(cur - 1));
    if (next) next.addEventListener("click", () => go(cur + 1));
    track.addEventListener("keydown", (e) => {
      if (e.key === "ArrowRight" || e.key === "ArrowLeft") {
        e.preventDefault();
        go(cur + (e.key === "ArrowRight" ? 1 : -1));
      }
    });
    mark(0);
    settle();
  }

  /* ---- Boot ---- */
  function boot() {
    applyRelease();
    initMenu();
    video.init();
    $$("[data-slider]").forEach(initSlider);
    $$(".lang-switch button[data-lang]").forEach((b) => {
      b.addEventListener("click", () => setLang(b.getAttribute("data-lang"), { save: true }));
    });
    setLang(detectLang(), { save: false });
  }

  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", boot);
  else boot();
})();
