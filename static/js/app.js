// Oxibill — petits comportements communs (sans dépendance).
(function () {
  const $ = (s, r = document) => r.querySelector(s);
  const $$ = (s, r = document) => Array.from(r.querySelectorAll(s));
  window.OXI = window.OXI || {};
  OXI.csrf = () => (document.querySelector('meta[name=csrf-token]') || {}).content || '';

  // fetch JSON avec CSRF
  OXI.post = async (url, data) => {
    const r = await fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': OXI.csrf() }, body: JSON.stringify(data || {}) });
    const ct = r.headers.get('content-type') || '';
    const body = ct.includes('json') ? await r.json() : await r.text();
    if (!r.ok) throw new Error((body && body.error) || body || r.statusText);
    return body;
  };
  OXI.toast = (msg, kind = 'info') => {
    const t = document.createElement('div');
    t.className = 'toast toast-' + kind; t.textContent = msg;
    const x = document.createElement('button'); x.className = 'toast-x'; x.textContent = '×'; t.appendChild(x);
    $('#toasts').appendChild(t); setTimeout(() => t.remove(), 6000);
  };

  // Toasts : fermeture + auto-masquage
  document.addEventListener('click', e => { if (e.target.classList.contains('toast-x')) e.target.parentElement.remove(); });
  $$('.toast').forEach(t => setTimeout(() => t.remove(), 7000));

  // Mode clair/sombre
  $$('[data-mode-toggle]').forEach(b => b.addEventListener('click', () => {
    const h = document.documentElement; const m = h.dataset.theme === 'light' ? 'dark' : 'light';
    h.dataset.theme = m; try { localStorage.setItem('oxi-mode', m); } catch (e) {}
  }));

  // data-toggle="#id" : ouvre/ferme un élément (menu mobile)
  $$('[data-toggle]').forEach(b => b.addEventListener('click', () => { const t = $(b.dataset.toggle); t && t.classList.toggle('open'); }));

  // data-confirm="Message" sur un bouton/formulaire
  document.addEventListener('submit', e => {
    const f = e.target; const btn = e.submitter;
    const msg = (btn && btn.dataset.confirm) || f.dataset.confirm;
    if (msg && !confirm(msg)) { e.preventDefault(); return; }
    if (btn && !btn.dataset.noLoading) { setTimeout(() => { btn.disabled = true; btn.dataset.label = btn.textContent; btn.textContent = '…'; }, 0); }
  });

  // Onglets : <div class="tabs" data-tabs> <button data-tab="x"> ... <div class="tab-panel" id="tab-x">
  $$('[data-tabs]').forEach(tabs => {
    const btns = $$('[data-tab]', tabs);
    const show = id => { btns.forEach(b => b.classList.toggle('active', b.dataset.tab === id)); $$('.tab-panel').forEach(p => p.classList.toggle('active', p.id === 'tab-' + id)); };
    btns.forEach(b => b.addEventListener('click', e => { e.preventDefault(); show(b.dataset.tab); history.replaceState(null, '', '#' + b.dataset.tab); }));
    const h = location.hash.slice(1); show(btns.some(b => b.dataset.tab === h) ? h : (btns[0] && btns[0].dataset.tab));
  });

  // Copie au clic : <span class="copy" data-copy="valeur">
  document.addEventListener('click', e => {
    const el = e.target.closest('[data-copy]'); if (!el) return;
    navigator.clipboard.writeText(el.dataset.copy || el.textContent.trim()).then(() => OXI.toast('Copié', 'success'));
  });

  // Afficher/masquer un mot de passe : <button data-reveal="#input">
  $$('[data-reveal]').forEach(b => b.addEventListener('click', () => { const i = $(b.dataset.reveal); i.type = i.type === 'password' ? 'text' : 'password'; }));
})();
