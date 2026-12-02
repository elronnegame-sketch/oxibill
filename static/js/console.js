// Oxibill — console des services : noVNC (VNC), xterm.js (protocole Wings) ou console externe.
// Les jetons du panel ne transitent jamais par le navigateur : /console/info renvoie l'URL du relais
// WebSocket d'Oxibill (ticket à usage unique) et, pour VNC, le mot de passe VNC.
(function () {
  'use strict';
  const CFG = window.OXI_CONSOLE || {};
  const base = '/client/services/' + CFG.id;
  const $ = s => document.querySelector(s);
  const $$ = s => Array.from(document.querySelectorAll(s));
  const NOVNC_SOURCES = [
    // Sources ES modules natives de noVNC (le paquet npm ne fournit que du CommonJS dans lib/).
    'https://cdn.jsdelivr.net/gh/novnc/noVNC@v1.5.0/core/rfb.js',
    // Repli : conversion ESM du paquet npm par jsDelivr.
    'https://cdn.jsdelivr.net/npm/@novnc/novnc@1.5.0/lib/rfb.js/+esm',
  ];

  const msgEl = $('#c-msg'), stateEl = $('#c-state'), dotEl = $('#c-dot'), reconnectBtn = $('#btn-reconnect');
  const esc = s => String(s == null ? '' : s).replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  const showMsg = (html) => { msgEl.innerHTML = html; msgEl.hidden = !html; };
  const setConn = (label, cls) => { stateEl.textContent = label; dotEl.className = 'state-dot ' + (cls || ''); };
  const wsUrl = path => (location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + path;
  const fmtBytes = b => { b = Number(b) || 0; const u = ['o', 'Ko', 'Mo', 'Go', 'To']; let i = 0; while (b >= 1024 && i < u.length - 1) { b /= 1024; i++; } return b.toLocaleString('fr-FR', { maximumFractionDigits: i ? 1 : 0 }) + ' ' + u[i]; };

  async function fetchInfo() {
    const r = await fetch(base + '/console/info', { headers: { Accept: 'application/json' }, cache: 'no-store' });
    let d = {}; try { d = await r.json(); } catch (e) { /* réponse non JSON */ }
    if (!r.ok) throw new Error(d.error || ('Erreur ' + r.status));
    return d;
  }

  function failed(message) {
    setConn('Déconnecté', 'off');
    showMsg('<p>' + esc(message) + '</p>');
    reconnectBtn.hidden = false;
  }

  // ---- Plein écran ----
  const fsBtn = $('#btn-fs');
  if (fsBtn) fsBtn.addEventListener('click', () => {
    if (document.fullscreenElement) document.exitFullscreen();
    else document.documentElement.requestFullscreen().catch(() => OXI.toast('Plein écran indisponible', 'warning'));
  });

  // ---- Alimentation (VNC / externe : API ; terminal : via le websocket Wings) ----
  let sendWings = null;
  const powerBtns = Array.from(document.querySelectorAll('[data-power]'));
  powerBtns.forEach(b => b.addEventListener('click', async () => {
    const action = (CFG.kind === 'terminal' && b.dataset.powerTerminal) || b.dataset.power;
    if ((action === 'kill' || action === 'stop') && !confirm('Forcer l\'arrêt ? Les données non enregistrées peuvent être perdues.')) return;
    powerBtns.forEach(x => x.disabled = true);
    setTimeout(() => powerBtns.forEach(x => x.disabled = false), 5000);
    if (CFG.kind === 'terminal' && sendWings && sendWings({ event: 'set state', args: [action] })) {
      OXI.toast('Action envoyée', 'success');
      return;
    }
    try { const d = await OXI.post(base + '/power/' + action, {}); OXI.toast(d.message || 'Action envoyée', 'success'); }
    catch (e) { OXI.toast(e.message, 'error'); }
  }));

  // =====================================================================
  // VNC (noVNC)
  // =====================================================================
  async function loadRFB() {
    let lastErr;
    for (const src of NOVNC_SOURCES) {
      try { const m = await import(src); return m.default || m.RFB; } catch (e) { lastErr = e; }
    }
    throw new Error('Impossible de charger noVNC (' + (lastErr && lastErr.message) + ')');
  }

  function startVnc(firstInfo) {
    const screen = $('#vnc-screen');
    const cadBtn = $('#btn-cad'), clipBtn = $('#btn-clip'), scaleBtn = $('#btn-scale');
    const clipPanel = $('#clip-panel'), clipText = $('#clip-text');
    let rfb = null, RFB = null, scale = true;

    const enable = on => { cadBtn.disabled = !on; clipBtn.disabled = !on; };

    async function connect() {
      reconnectBtn.hidden = true; enable(false);
      setConn('Connexion…', 'mid'); showMsg('Connexion à la console…');
      try {
        if (!RFB) RFB = await loadRFB();
        const info = firstInfo || await fetchInfo(); firstInfo = null;
        if (info.type !== 'vnc') throw new Error('Type de console inattendu.');
        screen.innerHTML = '';
        rfb = new RFB(screen, wsUrl(info.ws), { credentials: { password: info.password || '' }, wsProtocols: ['binary'] });
        rfb.scaleViewport = scale;
        rfb.resizeSession = false;
        rfb.focusOnClick = true;
        rfb.background = '#000';
        rfb.addEventListener('connect', () => { setConn('Connecté', 'on'); showMsg(''); enable(true); rfb.focus(); });
        rfb.addEventListener('disconnect', e => {
          enable(false); rfb = null;
          failed(e.detail && e.detail.clean ? 'Console déconnectée.' : 'Connexion à la console perdue.');
        });
        rfb.addEventListener('credentialsrequired', e => {
          const types = (e.detail && e.detail.types) || ['password'];
          const creds = {};
          if (types.includes('username')) creds.username = prompt('Nom d\'utilisateur VNC :') || '';
          if (types.includes('password')) creds.password = info.password || prompt('Mot de passe VNC :') || '';
          rfb.sendCredentials(creds);
        });
        rfb.addEventListener('securityfailure', e => failed('Authentification VNC refusée' + (e.detail && e.detail.reason ? ' : ' + e.detail.reason : '.')));
        rfb.addEventListener('clipboard', e => { clipText.value = e.detail.text; });
        rfb.addEventListener('desktopname', e => { if (e.detail.name) document.title = e.detail.name + ' · Console'; });
      } catch (e) { failed(e.message); }
    }

    cadBtn.addEventListener('click', () => { if (rfb) { rfb.sendCtrlAltDel(); rfb.focus(); } });
    clipBtn.addEventListener('click', () => { clipPanel.hidden = !clipPanel.hidden; if (!clipPanel.hidden) clipText.focus(); });
    $('#clip-close').addEventListener('click', () => { clipPanel.hidden = true; rfb && rfb.focus(); });
    $('#clip-send').addEventListener('click', () => { if (rfb) { rfb.clipboardPasteFrom(clipText.value); OXI.toast('Presse-papier envoyé', 'success'); } });
    $('#clip-type').addEventListener('click', async () => {
      if (!rfb) return;
      const text = clipText.value;
      if (text.length > 2000 && !confirm('Taper ' + text.length + ' caractères ?')) return;
      for (const ch of text) {
        const cp = ch.codePointAt(0);
        const keysym = ch === '\n' ? 0xff0d : ch === '\t' ? 0xff09 : cp < 0x100 ? cp : 0x01000000 + cp;
        rfb.sendKey(keysym, null);
        await new Promise(r => setTimeout(r, 8));
      }
      rfb.focus();
    });
    scaleBtn.addEventListener('click', () => {
      scale = !scale; scaleBtn.textContent = scale ? 'Ajuster' : 'Taille réelle';
      if (rfb) { rfb.scaleViewport = scale; rfb.clipViewport = !scale; }
    });
    reconnectBtn.onclick = connect;
    connect();
  }

  // =====================================================================
  // Terminal (xterm.js + protocole Wings)
  // =====================================================================
  function startTerminal(firstInfo) {
    if (typeof window.Terminal !== 'function') { failed('Impossible de charger le terminal (xterm.js).'); return; }
    const term = new window.Terminal({
      convertEol: true, disableStdin: true, cursorBlink: false, scrollback: 5000, fontSize: 13,
      fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Consolas, monospace',
      theme: { background: '#000000', foreground: '#e5e7eb' },
    });
    const fit = new window.FitAddon.FitAddon();
    term.loadAddon(fit);
    term.open($('#term'));
    const doFit = () => { try { fit.fit(); } catch (e) { /* conteneur masqué */ } };
    doFit();
    window.addEventListener('resize', doFit);
    document.addEventListener('fullscreenchange', () => setTimeout(doFit, 100));

    const cmdIn = $('#cmd'), cmdBtn = $('#cmd-send');
    const STATES = { running: ['En ligne', 'on'], offline: ['Arrêté', 'off'], starting: ['Démarrage…', 'mid'], stopping: ['Arrêt…', 'mid'] };
    let ws = null, authed = false, retries = 0, closedByUs = false;
    const history = []; let hIdx = -1;

    const setInput = on => { cmdIn.disabled = !on; cmdBtn.disabled = !on; };
    sendWings = obj => { if (ws && ws.readyState === 1 && authed) { ws.send(JSON.stringify(obj)); return true; } return false; };
    const sys = (txt, color) => term.writeln('\x1b[' + (color || '1;33') + 'm[Oxibill]\x1b[0m ' + txt);

    async function connect() {
      reconnectBtn.hidden = true; authed = false; setInput(false);
      setConn('Connexion…', 'mid'); showMsg('');
      let info;
      try { info = firstInfo || await fetchInfo(); firstInfo = null; } catch (e) { failed(e.message); return; }
      if (info.type !== 'terminal') { failed('Type de console inattendu.'); return; }
      closedByUs = false;
      ws = new WebSocket(wsUrl(info.ws));
      ws.onopen = () => { setConn('Authentification…', 'mid'); };
      ws.onmessage = ev => {
        let m; try { m = JSON.parse(ev.data); } catch (e) { return; }
        const a = m.args || [];
        switch (m.event) {
          case 'auth success':
            setConn('Connecté', 'on'); setInput(true); retries = 0;
            if (!authed) { authed = true; ws.send(JSON.stringify({ event: 'send logs', args: [null] })); ws.send(JSON.stringify({ event: 'send stats', args: [null] })); }
            break;
          case 'console output': a.forEach(l => term.writeln(String(l))); break;
          case 'install output': a.forEach(l => term.writeln('\x1b[2m' + String(l) + '\x1b[0m')); break;
          case 'install started': sys('Installation démarrée…'); break;
          case 'install completed': sys('Installation terminée.', '1;32'); break;
          case 'status': {
            const s = STATES[a[0]] || [a[0], '']; setConn(s[0], s[1]);
            sys('État du serveur : ' + s[0].toLowerCase(), '1;36');
            break;
          }
          case 'stats': {
            let s = a[0]; try { if (typeof s === 'string') s = JSON.parse(s); } catch (e) { break; }
            if (!s) break;
            const cpu = $('#s-cpu'), mem = $('#s-mem'), disk = $('#s-disk');
            if (cpu) cpu.textContent = (Math.round((s.cpu_absolute || 0) * 10) / 10).toLocaleString('fr-FR') + ' %';
            if (mem) mem.textContent = fmtBytes(s.memory_bytes) + (s.memory_limit_bytes ? ' / ' + fmtBytes(s.memory_limit_bytes) : '');
            if (disk) disk.textContent = fmtBytes(s.disk_bytes);
            if (s.state && STATES[s.state]) setConn(STATES[s.state][0], STATES[s.state][1]);
            break;
          }
          case 'daemon message': a.forEach(l => sys(String(l))); break;
          case 'daemon error': a.forEach(l => sys(String(l), '1;31')); break;
          case 'jwt error': sys('Session de console invalide : ' + (a[0] || ''), '1;31'); break;
          case 'transfer status': case 'transfer logs': a.forEach(l => sys(String(l), '2')); break;
          default: break;
        }
      };
      ws.onclose = ev => {
        setInput(false); ws = null; authed = false;
        if (closedByUs) return;
        if (ev.code !== 1000 && retries < 3) {
          retries++;
          setConn('Reconnexion…', 'mid');
          setTimeout(connect, 1500 * retries);
          return;
        }
        failed(ev.reason ? 'Console fermée : ' + ev.reason : 'Console déconnectée.');
      };
    }

    $('#cmd-form').addEventListener('submit', e => {
      e.preventDefault();
      const c = cmdIn.value; if (!c.trim()) return;
      if (!sendWings({ event: 'send command', args: [c] })) { OXI.toast('Console non connectée', 'error'); return; }
      if (history[0] !== c) history.unshift(c);
      if (history.length > 100) history.pop();
      hIdx = -1; cmdIn.value = '';
    });
    cmdIn.addEventListener('keydown', e => {
      if (e.key === 'ArrowUp' && history.length) { hIdx = Math.min(hIdx + 1, history.length - 1); cmdIn.value = history[hIdx]; e.preventDefault(); }
      else if (e.key === 'ArrowDown') { hIdx = Math.max(hIdx - 1, -1); cmdIn.value = hIdx < 0 ? '' : history[hIdx]; e.preventDefault(); }
    });
    const clearBtn = $('#btn-clear'); if (clearBtn) clearBtn.addEventListener('click', () => term.clear());
    reconnectBtn.onclick = () => { retries = 0; connect(); };
    window.addEventListener('beforeunload', () => { closedByUs = true; if (ws) ws.close(1000); });
    connect();
  }

  // =====================================================================
  // Console externe (lien / iframe optionnelle)
  // =====================================================================
  function startExternal(info) {
    if (!info.url || !/^https?:\/\//i.test(info.url)) { failed('Aucune URL de console valide fournie.'); return; }
    const frame = $('#ext-frame'), link = $('#btn-ext'), frameBtn = $('#btn-frame');
    link.href = info.url;
    setConn('Console externe', 'on');
    showMsg('<p>Cette console s\'ouvre dans le panel de gestion.</p>' +
      '<a class="btn btn-primary" href="' + esc(info.url) + '" target="_blank" rel="noopener">Ouvrir la console ↗</a> ' +
      '<button type="button" class="btn" id="msg-frame">Afficher ici</button>' +
      '<p class="small muted mt-2">Si l\'affichage intégré reste vide, le panel l\'interdit : utilisez le nouvel onglet.</p>');
    const toggle = () => {
      const show = frame.hidden;
      if (show && !frame.src) frame.src = info.url;
      frame.hidden = !show; msgEl.hidden = show;
      frameBtn.textContent = show ? 'Masquer' : 'Afficher ici';
    };
    frameBtn.onclick = toggle;
    $('#msg-frame').addEventListener('click', toggle);
  }

  // =====================================================================
  // Démarrage : le type réel vient de /console/info (les capabilities ne sont qu'un indice).
  // =====================================================================
  const loadScript = src => new Promise((res, rej) => { const s = document.createElement('script'); s.src = src; s.onload = res; s.onerror = () => rej(new Error('Chargement impossible : ' + src)); document.head.appendChild(s); });
  const loadCss = href => { const l = document.createElement('link'); l.rel = 'stylesheet'; l.href = href; document.head.appendChild(l); };
  async function loadXterm() {
    if (typeof window.Terminal === 'function' && window.FitAddon) return;
    loadCss('https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/css/xterm.css');
    await loadScript('https://cdn.jsdelivr.net/npm/@xterm/xterm@5.5.0/lib/xterm.js');
    await loadScript('https://cdn.jsdelivr.net/npm/@xterm/addon-fit@0.10.0/lib/addon-fit.js');
  }

  async function boot() {
    reconnectBtn.hidden = true;
    setConn('Connexion…', 'mid'); showMsg('Connexion à la console…');
    let info;
    try { info = await fetchInfo(); } catch (e) { failed(e.message); reconnectBtn.onclick = boot; return; }
    CFG.kind = info.type;
    $$('[data-kind]').forEach(el => { el.hidden = el.dataset.kind !== info.type; });
    if (info.type === 'vnc') startVnc(info);
    else if (info.type === 'terminal') {
      try { await loadXterm(); } catch (e) { failed('Impossible de charger le terminal (xterm.js).'); reconnectBtn.onclick = boot; return; }
      startTerminal(info);
    } else if (info.type === 'external') startExternal(info);
    else failed('Type de console inconnu.');
  }
  boot();
})();
