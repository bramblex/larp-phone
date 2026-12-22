(function () {
  const I18N = window.LARPPHONE_I18N;
  const STORAGE_KEY = "larpphone_site_lang";

  const CLIPS = {
    gba: {
      src: "assets/videos/demo-gba-nightdrive.mp4",
      poster: "assets/images/game-gba-night.webp",
      titleKey: "theater.c1Title",
      descKey: "theater.c1Desc",
    },
    drama: {
      src: "assets/videos/demo-drama-lyrics.mp4",
      poster: "assets/images/game-car-drama.webp",
      titleKey: "theater.c2Title",
      descKey: "theater.c2Desc",
    },
    rooftop: {
      src: "assets/videos/demo-rooftop-switch.mp4",
      poster: "assets/images/game-rooftop-home.webp",
      titleKey: "theater.c3Title",
      descKey: "theater.c3Desc",
    },
  };

  const DEV_SNIPPETS = {
    track1: {
      filename: "x-phone/app.json  (Track 1 · Remote URL · ~5 KB · 0 .exe)",
      code: `{
  "id": "x-phone",
  "name": "X (Twitter)",
  "version": "0.2.0",
  "min_phone_protocol": 1,
  "accent": "#1d9bf0",
  "webapp": {
    "url": "https://x.com/home",
    "login_url": "https://x.com/i/flow/login",
    "inject_js": ["scripts/nav.js"],
    "auto_audio_focus": true,
    "auto_mute_on_blur": true
  },
  "settings_schema": [
    { "key": "proxy", "label": "Proxy URL", "type": "string", "default": "" }
  ]
}`,
    },
    track2: {
      filename: "static-notes/app.json + www/app.js  (Track 2 · Static H5 · Permanent VirtualHost)",
      code: `// app.json — served at https-like Secure Context: http://static-notes.larpphone.local/
{
  "id": "static-notes",
  "name": "Leonida Notes",
  "version": "1.0.0",
  "webapp": { "static_dir": "www", "url": "/index.html" }
}

// www/app.js — 10-key input + live Gamepad/KBM hint sync + native overlay notification
const sdk = window.larpPhoneApp;
sdk.onInput(({ key, phase }) => {
  if (phase !== "press") return;
  if (key === "back") sdk.exit("user_back");
  if (key === "confirm") sdk.notify({ title: "Saved", body: "Note synced", priority: "normal" });
});
sdk.onInputMode((mode, hints) => renderFooterHints(hints)); // auto switches Xbox <-> PC KBM`,
    },
    track3: {
      filename: "my-backend-app/app.json  (Track 3 · Managed Local Backend · Port 0 Auto-Proxy)",
      code: `{
  "id": "my-drama-app",
  "name": "My Local WebApp",
  "version": "0.2.0",
  "webapp": {
    "url": "/",
    "login_url": "/settings",
    "backend": {
      "command": "python",
      "args": ["server.py"],
      "port": 0,
      "ready_path": "/health"
    }
  }
}
// Host injects env: LARP_BACKEND_PORT, LARP_PHONE_DATA_DIR, LARP_WEBAPP_ORIGIN
// Reverse-proxied under http://my-drama-app.larpphone.local/ (cookies & IndexedDB never break!)`,
    },
    track4: {
      filename: "gba-emu/app.json + verify  (Track 4 · Explicit Native · Dual Named Pipes)",
      code: `// app.json (explicit "runtime": "native" required)
{
  "id": "gba-emu",
  "name": "GBA Handheld",
  "runtime": "native",
  "entry": { "cmd": "gba-emu.exe" }
}

# Zero-GTA6 static validation & live Dual Named Pipe E2E screenshot verification:
python .agents/skills/larp-phone-app-adapter/scripts/validate_lpa.py dist/gba-emu.lpa
python .agents/skills/larp-phone-app-adapter/scripts/mock_phone_verifier.py \\
  --manifest path/to/app.json --phone-exe .\\larp-phone.exe --dump-png preview.png`,
    },
  };

  let currentLang = detectInitialLang();
  let activeClip = "gba";
  let phoneScreen = "home";
  let phoneTheme = "sunset";
  let activeDevTrack = "track1";

  function detectInitialLang() {
    const params = new URLSearchParams(window.location.search);
    const q = (params.get("lang") || "").toLowerCase();
    if (q === "en" || q === "zh") return q;
    const saved = localStorage.getItem(STORAGE_KEY);
    if (saved === "en" || saved === "zh") return saved;
    const navLang = (navigator.language || "zh").toLowerCase();
    return navLang.startsWith("zh") ? "zh" : "en";
  }

  function getPath(obj, path) {
    return path.split(".").reduce((acc, k) => (acc && acc[k] !== undefined ? acc[k] : undefined), obj);
  }

  function t(key) {
    const val = getPath(I18N[currentLang], key);
    if (val !== undefined) return val;
    return getPath(I18N.zh, key) || key;
  }

  function applyI18n(lang) {
    currentLang = lang;
    localStorage.setItem(STORAGE_KEY, lang);
    document.documentElement.lang = lang === "zh" ? "zh-CN" : "en";
    document.title = t("_meta.title");
    const descMeta = document.querySelector('meta[name="description"]');
    if (descMeta) descMeta.setAttribute("content", t("_meta.desc"));

    document.querySelectorAll("[data-i18n]").forEach((el) => {
      const key = el.getAttribute("data-i18n");
      el.textContent = t(key);
    });

    document.querySelectorAll("[data-i18n-html]").forEach((el) => {
      const key = el.getAttribute("data-i18n-html");
      el.innerHTML = t(key);
    });

    document.querySelectorAll(".lang-btn").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.lang === lang);
    });

    updateHeroPlayBtn();
    updateTheaterCaption();
    updateCopyBtnLabel(false);
  }

  function updateHeroPlayBtn() {
    const heroVideo = document.getElementById("hero-video");
    const btn = document.getElementById("hero-play-toggle");
    if (!heroVideo || !btn) return;
    btn.textContent = heroVideo.paused ? t("hero.btnPlay") : t("hero.btnPause");
  }

  function updateTheaterCaption() {
    const clip = CLIPS[activeClip];
    if (!clip) return;
    const h = document.getElementById("theater-title");
    const p = document.getElementById("theater-desc");
    if (h) h.textContent = t(clip.titleKey);
    if (p) p.textContent = t(clip.descKey);
  }

  function selectClip(clipId, autoplay) {
    if (!CLIPS[clipId]) return;
    activeClip = clipId;
    const clip = CLIPS[clipId];
    const video = document.getElementById("theater-video");
    if (video) {
      video.pause();
      video.setAttribute("poster", clip.poster);
      video.src = clip.src;
      video.load();
      if (autoplay) {
        video.play().catch(() => {});
      }
    }
    document.querySelectorAll(".clip-card").forEach((card) => {
      card.classList.toggle("active", card.dataset.clip === clipId);
    });
    updateTheaterCaption();
  }

  function updatePhonePreview() {
    const img = document.getElementById("phone-preview-img");
    const swatches = document.getElementById("phone-theme-swatches");
    if (!img) return;
    let src = "assets/images/ui-phone-home-sunset.webp";
    if (phoneScreen === "home") {
      src = `assets/images/ui-phone-home-${phoneTheme}.webp`;
      if (swatches) swatches.style.opacity = "1";
    } else if (phoneScreen === "music") {
      src = "assets/images/ui-phone-music.webp";
      if (swatches) swatches.style.opacity = "0.45";
    } else if (phoneScreen === "settings") {
      src = "assets/images/ui-phone-settings.webp";
      if (swatches) swatches.style.opacity = "0.45";
    }
    img.src = src;
    document.querySelectorAll("[data-phone-screen]").forEach((b) => {
      b.classList.toggle("active", b.dataset.phoneScreen === phoneScreen);
    });
    document.querySelectorAll("[data-phone-theme]").forEach((b) => {
      b.classList.toggle("active", b.dataset.phoneTheme === phoneTheme);
    });
  }

  function setControlsMode(mode) {
    document.querySelectorAll(".mode-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.ctrlMode === mode);
    });
    document.querySelectorAll(".col-gp").forEach((el) => {
      el.classList.toggle("col-dim", mode === "kbm");
    });
    document.querySelectorAll(".col-kb").forEach((el) => {
      el.classList.toggle("col-dim", mode === "gamepad");
    });
  }

  function selectDevTrack(trackId) {
    if (!DEV_SNIPPETS[trackId]) return;
    activeDevTrack = trackId;
    const item = DEV_SNIPPETS[trackId];
    const fnEl = document.getElementById("dev-code-filename");
    const codeEl = document.getElementById("dev-code-content");
    if (fnEl) fnEl.textContent = item.filename;
    if (codeEl) codeEl.textContent = item.code;
    document.querySelectorAll("[data-dev-track]").forEach((b) => {
      b.classList.toggle("active", b.dataset.devTrack === trackId);
    });
    updateCopyBtnLabel(false);
  }

  function updateCopyBtnLabel(copied) {
    const btn = document.getElementById("dev-copy-btn");
    if (btn) btn.textContent = copied ? t("dev.copied") : t("dev.copy");
  }

  function openLightbox(src, caption) {
    const lb = document.getElementById("lightbox");
    const img = document.getElementById("lightbox-img");
    const cap = document.getElementById("lightbox-caption");
    if (!lb || !img) return;
    img.src = src;
    if (cap) cap.textContent = caption || "";
    lb.classList.add("open");
    document.body.style.overflow = "hidden";
  }

  function closeLightbox() {
    const lb = document.getElementById("lightbox");
    if (!lb) return;
    lb.classList.remove("open");
    document.body.style.overflow = "";
  }

  async function hydrateLatestRelease() {
    try {
      const res = await fetch("https://api.github.com/repos/bramblex/larp-phone/releases/latest", {
        headers: { Accept: "application/vnd.github+json" },
      });
      if (!res.ok) return;
      const data = await res.json();
      if (!data || !data.tag_name) return;
      const zip = (data.assets || []).find((a) => a.name && a.name.endsWith(".zip"));
      const pill = document.getElementById("release-pill-text");
      if (pill) {
        pill.textContent =
          (currentLang === "zh" ? "最新整合包 · " : "Latest Bundle · ") + data.tag_name;
      }
      if (zip && zip.browser_download_url) {
        document.querySelectorAll("[data-latest-zip]").forEach((a) => {
          a.setAttribute("href", zip.browser_download_url);
        });
      }
    } catch (_) {
      // Fallback links to latest release tag stay active
    }
  }

  document.addEventListener("DOMContentLoaded", () => {
    // Language switcher
    document.querySelectorAll(".lang-btn").forEach((btn) => {
      btn.addEventListener("click", () => applyI18n(btn.dataset.lang));
    });

    // Mobile menu
    const menuBtn = document.getElementById("mobile-menu-btn");
    const navLinks = document.getElementById("nav-links");
    if (menuBtn && navLinks) {
      menuBtn.addEventListener("click", () => navLinks.classList.toggle("open"));
      navLinks.querySelectorAll("a").forEach((a) => {
        a.addEventListener("click", () => navLinks.classList.remove("open"));
      });
    }

    // Hero video pause/play
    const heroVideo = document.getElementById("hero-video");
    const heroBtn = document.getElementById("hero-play-toggle");
    if (heroVideo && heroBtn) {
      heroBtn.addEventListener("click", () => {
        if (heroVideo.paused) heroVideo.play().catch(() => {});
        else heroVideo.pause();
        updateHeroPlayBtn();
      });
      heroVideo.addEventListener("play", updateHeroPlayBtn);
      heroVideo.addEventListener("pause", updateHeroPlayBtn);
    }

    // Theater clip selector
    document.querySelectorAll(".clip-card").forEach((card) => {
      card.addEventListener("click", () => selectClip(card.dataset.clip, true));
    });

    // Phone OS showcase switcher
    document.querySelectorAll("[data-phone-screen]").forEach((btn) => {
      btn.addEventListener("click", () => {
        phoneScreen = btn.dataset.phoneScreen;
        updatePhonePreview();
      });
    });
    document.querySelectorAll("[data-phone-theme]").forEach((btn) => {
      btn.addEventListener("click", () => {
        phoneTheme = btn.dataset.phoneTheme;
        phoneScreen = "home";
        updatePhonePreview();
      });
    });

    // Controls mode switcher
    document.querySelectorAll(".mode-btn").forEach((btn) => {
      btn.addEventListener("click", () => setControlsMode(btn.dataset.ctrlMode));
    });

    // Developer tabs & copy
    document.querySelectorAll("[data-dev-track]").forEach((btn) => {
      btn.addEventListener("click", () => selectDevTrack(btn.dataset.devTrack));
    });
    const copyBtn = document.getElementById("dev-copy-btn");
    if (copyBtn) {
      copyBtn.addEventListener("click", async () => {
        const text = DEV_SNIPPETS[activeDevTrack].code;
        try {
          await navigator.clipboard.writeText(text);
          updateCopyBtnLabel(true);
          setTimeout(() => updateCopyBtnLabel(false), 1800);
        } catch (_) {}
      });
    }

    // Lightbox triggers
    document.querySelectorAll("[data-zoomable]").forEach((el) => {
      el.addEventListener("click", () => {
        const img = el.tagName === "IMG" ? el : el.querySelector("img");
        if (!img) return;
        const capEl = el.querySelector("[data-i18n]") || el.querySelector("figcaption");
        const cap = capEl ? capEl.textContent : img.alt || "";
        openLightbox(img.src, cap);
      });
    });
    const lbClose = document.getElementById("lightbox-close");
    const lb = document.getElementById("lightbox");
    if (lbClose) lbClose.addEventListener("click", closeLightbox);
    if (lb) {
      lb.addEventListener("click", (e) => {
        if (e.target === lb) closeLightbox();
      });
    }
    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape") closeLightbox();
    });

    // Init
    applyI18n(currentLang);
    selectClip("gba", false);
    updatePhonePreview();
    setControlsMode("both");
    selectDevTrack("track1");
    hydrateLatestRelease();
  });
})();
