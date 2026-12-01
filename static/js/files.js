// Oxibill — gestionnaire de fichiers des services (liste + éditeur).
(function () {
  'use strict';
  const $ = (s, r = document) => r.querySelector(s);
  const $$ = (s, r = document) => Array.from(r.querySelectorAll(s));
  const esc = s => String(s == null ? '' : s).replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  const fmtBytes = b => { b = Number(b) || 0; const u = ['o', 'Ko', 'Mo', 'Go', 'To']; let i = 0; while (b >= 1024 && i < u.length - 1) { b /= 1024; i++; } return b.toLocaleString('fr-FR', { maximumFractionDigits: i ? 1 : 0 }) + ' ' + u[i]; };

  // ------------------------------------------------------------- Dialogues
  $$('[data-dialog]').forEach(b => b.addEventListener('click', () => {
    const d = $(b.dataset.dialog); if (!d) return;
    d.showModal(); const i = $('input[type=text]', d); if (i) { i.value = ''; i.focus(); }
  }));
  $$('dialog [data-close]').forEach(b => b.addEventListener('click', () => b.closest('dialog').close()));

  // ------------------------------------------------------------- Liste
  const fm = $('#fm');
  if (fm) {
    const id = fm.dataset.id, dir = fm.dataset.dir || '/';
    const boxes = () => $$('input[name=names]');
    const all = $('#fm-all'), del = $('#fm-del'), sel = $('#fm-sel');
    const total = boxes().length;
    const refresh = () => {
      const n = boxes().filter(b => b.checked).length;
      del.disabled = n === 0;
      sel.textContent = n ? n + ' sélectionné' + (n > 1 ? 's' : '') + ' sur ' + total : total + ' élément' + (total > 1 ? 's' : '');
      if (all) { all.checked = n > 0 && n === total; all.indeterminate = n > 0 && n < total; }
    };
    if (all) all.addEventListener('change', () => { boxes().forEach(b => b.checked = all.checked); refresh(); });
    boxes().forEach(b => b.addEventListener('change', refresh));
    refresh();

    // Renommer
    const rf = $('#rename-form');
    $$('[data-rename]').forEach(b => b.addEventListener('click', () => {
      const from = b.dataset.rename;
      const to = prompt('Nouveau nom pour « ' + from + ' » :', from);
      if (to == null) return;
      const t = to.trim();
      if (!t || t === from) return;
      if (/[\/\\]/.test(t)) { OXI.toast('Le nom ne peut pas contenir de « / ».', 'error'); return; }
      rf.elements.from.value = from; rf.elements.to.value = t; rf.submit();
    }));

    // Envoi de fichiers : URL signée fournie par Oxibill, POST multipart direct vers le panel.
    const fileIn = $('#fm-file'), prog = $('#fm-progress'), drop = $('#fm-drop');
    $('#fm-upload-btn').addEventListener('click', () => fileIn.click());
    fileIn.addEventListener('change', () => { if (fileIn.files.length) upload(Array.from(fileIn.files)); fileIn.value = ''; });
    let depth = 0;
    drop.addEventListener('dragenter', e => { if (e.dataTransfer && Array.from(e.dataTransfer.types).includes('Files')) { e.preventDefault(); depth++; drop.classList.add('drag'); } });
    drop.addEventListener('dragover', e => { if (drop.classList.contains('drag')) e.preventDefault(); });
    drop.addEventListener('dragleave', () => { if (--depth <= 0) { depth = 0; drop.classList.remove('drag'); } });
    drop.addEventListener('drop', e => {
      e.preventDefault(); depth = 0; drop.classList.remove('drag');
      const files = Array.from((e.dataTransfer && e.dataTransfer.files) || []);
      if (files.length) upload(files);
    });

    const sendOne = (url, file, row) => new Promise((resolve, reject) => {
      const fd = new FormData(); fd.append('files', file, file.name);
      const xhr = new XMLHttpRequest();
      xhr.open('POST', url);
      xhr.upload.onprogress = e => { if (e.lengthComputable) { const p = Math.round(e.loaded / e.total * 100); $('.progress span', row).style.width = p + '%'; $('.pct', row).textContent = p + ' %'; } };
      xhr.onload = () => (xhr.status >= 200 && xhr.status < 300) ? resolve() : reject(new Error('HTTP ' + xhr.status));
      xhr.onerror = () => reject(new Error('Erreur réseau (CORS ou connexion)'));
      xhr.send(fd);
    });

    async function upload(files) {
      prog.hidden = false;
      prog.innerHTML = '<div class="row-between mb-2"><strong>Envoi de ' + files.length + ' fichier' + (files.length > 1 ? 's' : '') + '</strong><span class="muted small">Ne quittez pas la page</span></div>' +
        files.map((f, i) => '<div class="item" data-i="' + i + '"><span>' + esc(f.name) + ' <span class="muted small">(' + fmtBytes(f.size) + ')</span></span><div class="progress"><span style="width:0"></span></div><span class="pct small muted">0 %</span></div>').join('');
      let ok = 0;
      for (let i = 0; i < files.length; i++) {
        const row = $('[data-i="' + i + '"]', prog);
        try {
          // Une URL signée par fichier (elles sont courtes durées / parfois à usage unique).
          const d = await OXI.post('/client/services/' + id + '/files/upload-url', { dir });
          let url = d.url;
          if (!/[?&]directory=/.test(url)) url += (url.includes('?') ? '&' : '?') + 'directory=' + encodeURIComponent(d.dir || dir);
          await sendOne(url, files[i], row);
          ok++; $('.pct', row).textContent = '✓';
        } catch (e) {
          $('.pct', row).textContent = '✕'; $('.progress', row).classList.add('crit');
          OXI.toast(files[i].name + ' : ' + e.message, 'error');
        }
      }
      if (ok) { OXI.toast(ok + ' fichier' + (ok > 1 ? 's envoyés' : ' envoyé'), 'success'); setTimeout(() => location.reload(), 800); }
    }
  }

  // ------------------------------------------------------------- Éditeur
  const form = $('#fe-form');
  if (form) {
    const ta = $('#fe-content'), dirty = $('#fe-dirty');
    const initial = ta.value; let submitting = false;
    ta.addEventListener('input', () => { dirty.hidden = ta.value === initial; });
    // Tabulation dans l'éditeur
    ta.addEventListener('keydown', e => {
      if (e.key === 'Tab' && !e.ctrlKey && !e.metaKey && !e.altKey) {
        e.preventDefault();
        const s = ta.selectionStart, en = ta.selectionEnd;
        ta.setRangeText('  ', s, en, 'end'); ta.dispatchEvent(new Event('input'));
      }
    });
    document.addEventListener('keydown', e => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') { e.preventDefault(); submitting = true; form.requestSubmit(); }
    });
    form.addEventListener('submit', () => { submitting = true; });
    window.addEventListener('beforeunload', e => { if (!submitting && ta.value !== initial) { e.preventDefault(); e.returnValue = ''; } });
  }
})();
