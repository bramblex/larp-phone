// Built-in `window.larpPhoneApp` SDK injected automatically by Vice Phone WebView2 runtime.
// All outbound calls bridge over Rust IPC -> `LarpPhoneCtrl` Named Pipe (100% immune to site CSP).
(() => {
  if (window.larpPhoneApp) return;

  const boot = window.__LARP_PHONE_APP_BOOT__ || {};
  const inputListeners = new Set();
  const inputModeListeners = new Set();
  const localeListeners = new Set();
  const lifecycleListeners = new Set();
  const profileListeners = new Set();

  function normalizeLocale(raw) {
    const s = String(raw || '').trim().toLowerCase();
    return s.startsWith('zh') ? 'zh-CN' : 'en-US';
  }

  const KEY_HINTS_BY_LOCALE = Object.freeze({
    'zh-CN': Object.freeze({
      gamepad: Object.freeze({
        confirm: 'A',
        back: 'B',
        fn1: 'X',
        fn2: 'Y',
        lb: 'LB',
        rb: 'RB',
        toggle: 'R3',
        upDown: '↑↓',
        leftRight: '←→',
        nav: '方向键',
      }),
      kbm: Object.freeze({
        confirm: '左键/Enter',
        back: '右键/Back',
        fn1: 'R',
        fn2: 'F',
        lb: 'Q',
        rb: 'E',
        toggle: '中键/C',
        upDown: '滚轮/↑↓',
        leftRight: '←→',
        nav: '滚轮/方向键',
      }),
    }),
    'en-US': Object.freeze({
      gamepad: Object.freeze({
        confirm: 'A',
        back: 'B',
        fn1: 'X',
        fn2: 'Y',
        lb: 'LB',
        rb: 'RB',
        toggle: 'R3',
        upDown: '↑↓',
        leftRight: '←→',
        nav: 'D-Pad',
      }),
      kbm: Object.freeze({
        confirm: 'LMB/Enter',
        back: 'RMB/Back',
        fn1: 'R',
        fn2: 'F',
        lb: 'Q',
        rb: 'E',
        toggle: 'MMB/C',
        upDown: 'Wheel/↑↓',
        leftRight: '←→',
        nav: 'Wheel/Arrows',
      }),
    }),
  });

  function currentKeyHints() {
    const locMap = KEY_HINTS_BY_LOCALE[locale] || KEY_HINTS_BY_LOCALE['en-US'];
    return locMap[inputMode] || locMap.gamepad;
  }

  let focused = Boolean(boot.focused);
  let hostVersion = String(boot.hostVersion || '');
  let features = Object.freeze(Array.isArray(boot.features) ? boot.features.map(String) : []);
  let inputMode = boot.inputMode === 'kbm' ? 'kbm' : 'gamepad';
  let locale = normalizeLocale(boot.locale || navigator.language || 'zh-CN');
  let profileSet = String(boot.profileSet || 'default');
  let profile = Object.assign({}, boot.profile || {});
  let autoAudioFocus = boot.autoAudioFocus !== false;
  let autoMuteOnBlur = boot.autoMuteOnBlur !== false;
  const backgroundAudio = Boolean(boot.backgroundAudio);

  function postIpc(obj) {
    try {
      if (window.ipc && typeof window.ipc.postMessage === 'function') {
        window.ipc.postMessage(JSON.stringify(obj));
      }
    } catch (_) {}
  }

  function applyMediaVolume(percent) {
    const raw = percent === undefined ? profile.volume : percent;
    if (raw === undefined || raw === null) return;
    const vol = Math.max(0, Math.min(1, Number(raw) / 100));
    if (!Number.isFinite(vol)) return;
    document.querySelectorAll('video, audio').forEach((m) => {
      try {
        m.volume = vol;
        if (vol === 0) m.muted = true;
      } catch (_) {}
    });
  }

  function pauseAllMedia(mute) {
    const shouldMute = mute === undefined ? autoMuteOnBlur : Boolean(mute);
    document.querySelectorAll('video, audio').forEach((m) => {
      try {
        m.pause();
        if (shouldMute) m.muted = true;
      } catch (_) {}
    });
    postIpc({ type: 'audio_focus', action: 'release' });
  }

  function hasPlayingMedia() {
    const els = document.querySelectorAll('video, audio');
    for (let i = 0; i < els.length; i += 1) {
      const m = els[i];
      if (!m.paused && !m.ended) return true;
    }
    return false;
  }

  function onMediaEvent(ev) {
    if (!autoAudioFocus) return;
    const t = ev.target;
    if (!t || (t.tagName !== 'VIDEO' && t.tagName !== 'AUDIO')) return;
    if (ev.type === 'play') {
      applyMediaVolume();
      postIpc({ type: 'audio_focus', action: 'acquire' });
    } else if (ev.type === 'pause' || ev.type === 'ended') {
      if (!hasPlayingMedia()) {
        postIpc({ type: 'audio_focus', action: 'release' });
      }
    }
  }

  document.addEventListener('play', onMediaEvent, true);
  document.addEventListener('pause', onMediaEvent, true);
  document.addEventListener('ended', onMediaEvent, true);

  const mediaApi = Object.freeze({
    applyVolume: applyMediaVolume,
    pauseAll: pauseAllMedia,
    setAutoAudioFocus(enabled) {
      autoAudioFocus = Boolean(enabled);
    },
  });

  const sdk = {
    get version() { return 1; },
    get hostVersion() { return hostVersion; },
    get features() { return features; },
    get inputMode() { return inputMode; },
    get locale() { return locale; },
    get keyHints() { return currentKeyHints(); },
    get appId() { return String(boot.appId || ''); },
    get origin() { return String(boot.origin || location.origin); },
    get width() { return Number(boot.width || 512); },
    get height() { return Number(boot.height || 1024); },
    get mode() { return String(boot.mode || 'phone'); },
    get focused() { return focused; },
    get profileSet() { return profileSet; },
    get profile() { return Object.freeze(Object.assign({}, profile)); },
    media: mediaApi,

    onInput(cb) {
      if (typeof cb !== 'function') return () => {};
      inputListeners.add(cb);
      return () => inputListeners.delete(cb);
    },
    onInputMode(cb) {
      if (typeof cb !== 'function') return () => {};
      inputModeListeners.add(cb);
      return () => inputModeListeners.delete(cb);
    },
    onLocale(cb) {
      if (typeof cb !== 'function') return () => {};
      localeListeners.add(cb);
      return () => localeListeners.delete(cb);
    },
    onLifecycle(cb) {
      if (typeof cb !== 'function') return () => {};
      lifecycleListeners.add(cb);
      return () => lifecycleListeners.delete(cb);
    },
    onProfile(cb) {
      if (typeof cb !== 'function') return () => {};
      profileListeners.add(cb);
      return () => profileListeners.delete(cb);
    },

    exit(reason) {
      postIpc({ type: 'exit', reason: reason || 'user_back' });
    },
    toast(text, durationMs) {
      const payload = { type: 'toast', text: String(text || '') };
      if (typeof durationMs === 'number') payload.duration_ms = Math.max(300, Math.round(durationMs));
      postIpc(payload);
    },
    audioFocus(action) {
      if (action === 'acquire' || action === 'release') {
        postIpc({ type: 'audio_focus', action });
      }
    },
    notify(opts) {
      if (!opts || typeof opts !== 'object') return;
      postIpc({
        type: 'notification',
        title: String(opts.title || ''),
        body: String(opts.body || ''),
        badge_count: typeof opts.badgeCount === 'number' ? opts.badgeCount : undefined,
        priority: opts.priority || 'normal',
        duration_ms: typeof opts.durationMs === 'number' ? opts.durationMs : undefined,
        silent: typeof opts.silent === 'boolean' ? opts.silent : undefined,
        tag: typeof opts.tag === 'string' && opts.tag ? opts.tag : undefined,
      });
    },
    navigate(urlOrPath) {
      postIpc({ type: '__navigate', url: String(urlOrPath || '/') });
    },
  };

  Object.defineProperty(window, 'larpPhoneApp', {
    value: Object.freeze(sdk),
    writable: false,
    configurable: false,
  });

  // Internal dispatch hook invoked by Rust `larp-webview` bridge.
  Object.defineProperty(window, '__larpPhoneAppDispatch', {
    value(msg) {
      if (!msg || typeof msg !== 'object') return;
      switch (msg.type) {
        case 'input': {
          const ev = {
            key: String(msg.key || ''),
            phase: String(msg.phase || 'press'),
            repeat: Boolean(msg.repeat),
          };
          if (inputListeners.size > 0) {
            inputListeners.forEach((fn) => {
              try { fn(ev); } catch (_) {}
            });
          } else if (ev.phase !== 'release') {
            // Zero-script fallback navigation for simple static / local web pages
            if (ev.key === 'down') window.scrollBy({ top: 320, behavior: 'smooth' });
            else if (ev.key === 'up') window.scrollBy({ top: -320, behavior: 'smooth' });
            else if (ev.key === 'back') sdk.exit('user_back');
          }
          break;
        }
        case 'lifecycle': {
          const st = String(msg.state || '');
          if (st === 'focus') {
            focused = true;
            applyMediaVolume();
          } else if (st === 'blur' || st === 'suspend') {
            focused = false;
            const userAutoMute = profile.auto_mute_on_blur !== false;
            if (autoMuteOnBlur && userAutoMute && !backgroundAudio) {
              pauseAllMedia(true);
            }
          } else if (st === 'terminate') {
            focused = false;
            pauseAllMedia(true);
          }
          lifecycleListeners.forEach((fn) => {
            try { fn(st); } catch (_) {}
          });
          break;
        }
        case 'welcome': {
          if (typeof msg.host_version === 'string' && msg.host_version) {
            hostVersion = msg.host_version;
          }
          if (Array.isArray(msg.features)) {
            features = Object.freeze(msg.features.map(String));
          }
          if (typeof msg.locale === 'string' && msg.locale) {
            const nextLoc = normalizeLocale(msg.locale);
            if (locale !== nextLoc) {
              locale = nextLoc;
              const hints = currentKeyHints();
              localeListeners.forEach((fn) => {
                try { fn(locale, hints); } catch (_) {}
              });
            }
          }
          if (msg.input_mode === 'kbm' || msg.input_mode === 'gamepad') {
            if (inputMode !== msg.input_mode) {
              inputMode = msg.input_mode;
              const hints = currentKeyHints();
              inputModeListeners.forEach((fn) => {
                try { fn(inputMode, hints); } catch (_) {}
              });
            }
          }
          break;
        }
        case 'input_mode': {
          const nextMode = msg.mode === 'kbm' ? 'kbm' : 'gamepad';
          if (inputMode !== nextMode) {
            inputMode = nextMode;
            const hints = currentKeyHints();
            inputModeListeners.forEach((fn) => {
              try { fn(inputMode, hints); } catch (_) {}
            });
          }
          break;
        }
        case 'locale': {
          if (typeof msg.locale === 'string' && msg.locale) {
            const nextLoc = normalizeLocale(msg.locale);
            if (locale !== nextLoc) {
              locale = nextLoc;
              const hints = currentKeyHints();
              localeListeners.forEach((fn) => {
                try { fn(locale, hints); } catch (_) {}
              });
            }
          }
          break;
        }
        case 'profile': {
          if (typeof msg.profile_set === 'string') profileSet = msg.profile_set;
          if (msg.settings && typeof msg.settings === 'object') {
            profile = Object.assign({}, profile, msg.settings);
            if (typeof profile.auto_mute_on_blur === 'boolean') {
              autoMuteOnBlur = profile.auto_mute_on_blur;
            }
            applyMediaVolume();
            const snap = Object.freeze(Object.assign({}, profile));
            profileListeners.forEach((fn) => {
              try { fn(snap, profileSet); } catch (_) {}
            });
          }
          break;
        }
      }
    },
    writable: false,
    configurable: false,
  });
})();
