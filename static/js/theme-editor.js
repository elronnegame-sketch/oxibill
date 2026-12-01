// Oxibill — éditeur de thème : synchronisation des couleurs, préréglages et aperçu en direct (sans enregistrer).
(function () {
  'use strict';
  var form = document.getElementById('theme-form');
  var frame = document.getElementById('preview');
  if (!form || !frame) return;
  var presets = {};
  try { presets = JSON.parse(document.getElementById('theme-presets').textContent || '{}'); } catch (e) {}
  var previewMode = null; // null = suit le réglage « mode par défaut »
  var dirty = false;

  var COMMON = { primary: '--primary', primary_contrast: '--primary-contrast', accent: '--accent', success: '--success', warning: '--warning', danger: '--danger', radius: '--radius' };
  var PALETTE = { bg: '--bg', surface: '--surface', surface2: '--surface-2', border: '--border', text: '--text', muted: '--muted' };

  function field(k) { return document.querySelector('[data-theme-key="' + k + '"]') || form.elements[k]; }
  function val(k) { var f = field(k); if (!f) return ''; return f.type === 'checkbox' ? f.checked : String(f.value).trim(); }
  function hex6(v) {
    v = String(v || '').trim();
    if (/^#[0-9a-f]{6}$/i.test(v)) return v.toLowerCase();
    if (/^#[0-9a-f]{3}$/i.test(v)) return ('#' + v.slice(1).split('').map(function (c) { return c + c; }).join('')).toLowerCase();
    if (/^#[0-9a-f]{8}$/i.test(v)) return v.slice(0, 7).toLowerCase();
    return null;
  }
  function picker(k) { return document.querySelector('[data-color-for="' + k + '"]'); }
  function setVal(k, v) {
    var f = field(k); if (!f) return;
    f.value = v;
    var p = picker(k), h = hex6(v); if (p && h) p.value = h;
  }

  // Sélecteurs de couleur <-> champs texte
  document.querySelectorAll('[data-color-for]').forEach(function (p) {
    var text = field(p.dataset.colorFor); if (!text) return;
    var h = hex6(text.value); if (h) p.value = h;
    p.addEventListener('input', function () { text.value = p.value; changed(); });
    text.addEventListener('input', function () { var h = hex6(text.value); if (h) p.value = h; });
  });

  // Préréglages
  document.querySelectorAll('[data-preset]').forEach(function (b) {
    b.addEventListener('click', function () {
      var p = presets[b.dataset.preset]; if (!p) return;
      Object.keys(p.values).forEach(function (k) { setVal(k, p.values[k]); });
      document.querySelectorAll('[data-preset]').forEach(function (x) { x.classList.toggle('active', x === b); });
      changed();
      if (window.OXI && OXI.toast) OXI.toast('Préréglage « ' + p.label + ' » appliqué à l\'aperçu. Enregistrez pour le conserver.', 'info');
    });
  });

  // Suggestions de polices Google
  document.querySelectorAll('[data-font]').forEach(function (b) {
    b.addEventListener('click', function () {
      var f = b.dataset.font;
      setVal('font', f);
      setVal('font_url', 'https://fonts.googleapis.com/css2?family=' + f.replace(/ /g, '+') + ':wght@400;500;600;700&display=swap');
      changed();
    });
  });

  function effectiveMode() {
    var m = previewMode || val('mode');
    if (m === 'auto') m = window.matchMedia && matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark';
    return m === 'light' ? 'light' : 'dark';
  }

  // Applique les réglages du formulaire à l'iframe (variables CSS, attributs data-*, textes).
  function apply() {
    var doc;
    try { doc = frame.contentDocument; } catch (e) { return; }
    if (!doc || !doc.documentElement || !doc.head) return;
    var root = doc.documentElement, st = root.style;
    Object.keys(COMMON).forEach(function (k) { var v = val(k); if (v) st.setProperty(COMMON[k], v); });
    var font = val('font');
    if (font) st.setProperty('--font', "'" + font.replace(/'/g, '') + "',system-ui,-apple-system,Segoe UI,Roboto,sans-serif");
    var mode = effectiveMode();
    root.dataset.theme = mode;
    Object.keys(PALETTE).forEach(function (k) { var v = val(mode === 'light' ? 'light_' + k : k); if (v) st.setProperty(PALETTE[k], v); });
    if (val('layout')) root.dataset.layout = val('layout');
    if (val('navbar_style')) root.dataset.navbar = val('navbar_style');

    var fu = val('font_url'), link = doc.getElementById('oxi-preview-font');
    if (fu && /^https:\/\//.test(fu)) {
      if (!link) { link = doc.createElement('link'); link.rel = 'stylesheet'; link.id = 'oxi-preview-font'; doc.head.appendChild(link); }
      if (link.getAttribute('href') !== fu) link.setAttribute('href', fu);
    }
    var style = doc.getElementById('oxi-preview-css');
    if (!style) { style = doc.createElement('style'); style.id = 'oxi-preview-css'; doc.head.appendChild(style); }
    style.textContent = val('custom_css');

    var set = function (sel, text) { doc.querySelectorAll(sel).forEach(function (el) { el.textContent = text; }); };
    if (val('hero_title')) set('[data-hero-title]', val('hero_title'));
    set('[data-hero-subtitle]', val('hero_subtitle'));
    if (val('footer_text')) set('[data-footer-text]', val('footer_text'));
    var logo = val('logo_url');
    doc.querySelectorAll('[data-brand-logo]').forEach(function (img) { if (logo) img.src = logo; });
    var hero = val('hero_image');
    doc.querySelectorAll('[data-hero-image]').forEach(function (img) { if (hero) img.src = hero; });
  }

  var raf = 0;
  function changed() { dirty = true; cancelAnimationFrame(raf); raf = requestAnimationFrame(apply); }

  // Champs du formulaire et champs liés via l'attribut form="theme-form"
  document.addEventListener('input', function (e) { if (e.target.closest('#theme-form') || e.target.getAttribute('form') === 'theme-form') changed(); });
  document.addEventListener('change', function (e) { if (e.target.closest('#theme-form') || e.target.getAttribute('form') === 'theme-form') changed(); });
  frame.addEventListener('load', apply);

  // Barre d'outils de l'aperçu
  function seg(attr, cb) {
    document.querySelectorAll('[' + attr + ']').forEach(function (b) {
      b.addEventListener('click', function () {
        document.querySelectorAll('[' + attr + ']').forEach(function (x) { x.classList.toggle('active', x === b); });
        cb(b.getAttribute(attr));
      });
    });
  }
  seg('data-preview-src', function (src) { frame.src = src; });
  seg('data-preview-mode', function (m) { previewMode = m; apply(); });
  seg('data-preview-width', function (w) { frame.parentElement.classList.toggle('is-mobile', w === 'mobile'); });
  var rl = document.getElementById('preview-reload');
  if (rl) rl.addEventListener('click', function () { try { frame.contentWindow.location.reload(); } catch (e) { frame.src = frame.src; } });

  // Avertit avant de quitter avec des modifications non enregistrées
  form.addEventListener('submit', function () { dirty = false; });
  window.addEventListener('beforeunload', function (e) { if (dirty) { e.preventDefault(); e.returnValue = ''; } });
})();
