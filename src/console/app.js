const EXAMPLE_TEXT = {
  en: 'I was billed twice for the same invoice, please refund the duplicate.',
  fr: 'J\'ai été facturé deux fois pour la même facture, merci de rembourser le doublon.'
};
function exampleText() { return EXAMPLE_TEXT[LANG] || EXAMPLE_TEXT.en; }
function refreshExampleText() {
  const el = document.getElementById('test-text');
  if (!el.value.trim() || el.value === EXAMPLE_TEXT.en || el.value === EXAMPLE_TEXT.fr) el.value = exampleText();
}

const I18N = {
  en: {
    title: 'Rone — embedded console',
    brand_meta: 'System One · local console',
    brand_aria: 'Rone, home',
    h1: 'Decision console',
    intro: 'Profiles, models and presets in one place.',
    logout: 'Log out',
    login_heading: 'Sign in',
    login_hint: 'Protected server: enter the token (--token or RONE_SERVE_TOKEN). It will be kept in a cookie.',
    login_submit: 'Sign in',
    profiles: 'Profiles',
    label_name: 'name',
    api_key_placeholder: 'plain or env:VAR',
    profile_submit: 'Add / update',
    profiles_hint: 'Writes go to ~/.config/rone/rone.toml — omitted fields keep their existing value (the API key is never erased). Use ✎ to load a profile into the form; emptying min_confidence or timeout then clears it.',
    presets: 'Presets',
    preset_save: 'Save',
    preset_delete: 'Delete (user copy)',
    parsed_preset: 'Parsed preset',
    presets_hint: 'Server-side validation; writes only go to the user presets folder. Presets bundled with rone are read-only.',
    preset_new: 'New preset…',
    testlab: 'Test Lab',
    label_preset: 'preset',
    label_profile: 'profile',
    default_option: '(default)',
    test_submit: 'Run',
    dryrun_label: 'dry-run (do not send the request)',
    th_profile: 'profile',
    btn_default: 'default',
    default_note: '* = default profile (',
    badge_new: 'new preset — will be written to ~/.config/rone/presets',
    badge_user: 'user copy — editable',
    badge_bundled: 'bundled — read-only',
    err_preset_name: 'preset name is required',
    dryrun_result: 'dry-run — request built, not sent (model {model}):',
    word_model: 'model',
    th_question: 'question',
    th_answer: 'answer',
    th_confidence: 'confidence',
    th_probabilities: 'probabilities',
    word_score: 'score',
    word_yes: 'yes',
    word_no: 'no',
    unit_ms: 'ms',
    chip_user: 'user',
    err_http: 'HTTP',
    btn_delete_profile: 'Delete profile',
    btn_edit_profile: 'Edit profile',
    vars_summary: 'Variables ({{name}} placeholders)',
    vars_placeholder: 'name=value (one per line)',
    err_var: 'invalid variable (expected NAME=VALUE):',
    lang_group_aria: 'Language'
  },
  fr: {
    title: 'Rone — console embarquée',
    brand_meta: 'System One · console locale',
    brand_aria: 'Rone, accueil',
    h1: 'Console de décision',
    intro: 'Profils, modèles et presets au même endroit.',
    logout: 'Déconnexion',
    login_heading: 'Connexion',
    login_hint: 'Serveur protégé : saisissez le token (--token ou RONE_SERVE_TOKEN). Il sera conservé dans un cookie.',
    login_submit: 'Se connecter',
    profiles: 'Profils',
    label_name: 'nom',
    api_key_placeholder: 'plain ou env:VAR',
    profile_submit: 'Ajouter / modifier',
    profiles_hint: 'Écriture dans ~/.config/rone/rone.toml — les champs omis gardent leur valeur existante (la clé API n\'est jamais effacée). Utilisez ✎ pour charger un profil dans le formulaire ; vider min_confidence ou timeout l\'efface alors.',
    presets: 'Presets',
    preset_save: 'Enregistrer',
    preset_delete: 'Supprimer (copy user)',
    parsed_preset: 'Preset parsé',
    presets_hint: 'Validation server-side ; écriture uniquement dans le dossier presets de l\'user. Les presets livrés avec rone sont en lecture seule.',
    preset_new: 'Nouveau preset…',
    testlab: 'Test Lab',
    label_preset: 'preset',
    label_profile: 'profil',
    default_option: '(par défaut)',
    test_submit: 'Exécuter',
    dryrun_label: 'dry-run (ne pas envoyer la requête)',
    th_profile: 'profil',
    btn_default: 'défaut',
    default_note: '* = profil par défaut (',
    badge_new: 'nouveau preset — sera écrit dans ~/.config/rone/presets',
    badge_user: 'copy user — modifiable',
    badge_bundled: 'bundé — lecture seule',
    err_preset_name: 'nom de preset requis',
    dryrun_result: 'dry-run — requête construite, non envoyée (modèle {model}) :',
    word_model: 'modèle',
    th_question: 'question',
    th_answer: 'réponse',
    th_confidence: 'confiance',
    th_probabilities: 'probabilités',
    word_score: 'score',
    word_yes: 'oui',
    word_no: 'non',
    unit_ms: 'ms',
    chip_user: 'user',
    err_http: 'HTTP',
    btn_delete_profile: 'Supprimer le profil',
    btn_edit_profile: 'Modifier le profil',
    vars_summary: 'Variables (placeholders {{name}})',
    vars_placeholder: 'nom=valeur (une par ligne)',
    err_var: 'variable invalide (NOM=VALEUR attendu) :',
    lang_group_aria: 'Langue'
  }
};
let LANG = localStorage.getItem('rone_lang') === 'fr' ? 'fr' : 'en';

function t(key) { return I18N[LANG][key] || I18N.en[key] || key; }

function applyLang() {
  document.documentElement.lang = LANG;
  document.title = t('title');
  document.querySelectorAll('[data-i18n]').forEach(el => { el.textContent = t(el.getAttribute('data-i18n')); });
  document.querySelectorAll('[data-i18n-placeholder]').forEach(el => { el.placeholder = t(el.getAttribute('data-i18n-placeholder')); });
  document.querySelectorAll('[data-i18n-aria]').forEach(el => { el.setAttribute('aria-label', t(el.getAttribute('data-i18n-aria'))); });
  document.getElementById('lang-en').setAttribute('aria-pressed', LANG === 'en' ? 'true' : 'false');
  document.getElementById('lang-fr').setAttribute('aria-pressed', LANG === 'fr' ? 'true' : 'false');
  refreshExampleText();
}

function setLang(lang) {
  if (lang !== 'en' && lang !== 'fr') return;
  LANG = lang;
  localStorage.setItem('rone_lang', lang);
  applyLang();
  if (STATE) render();
}

document.getElementById('lang-en').onclick = () => setLang('en');
document.getElementById('lang-fr').onclick = () => setLang('fr');

let STATE = null;
let selectedPreset = null;

function esc(s) { return String(s).replace(/[<>&"']/g, c => ({ '<': '&lt;', '>': '&gt;', '&': '&amp;', '"': '&quot;', "'": '&#39;' }[c])); }
function dash(v) { return v == null ? '—' : esc(String(v)); }
function showErr(msg) { document.getElementById('err').textContent = msg; }

async function api(path, method, bodyObj) {
  const opts = { method: method || 'GET', headers: { 'Content-Type': 'application/json' } };
  if (bodyObj !== undefined) opts.body = JSON.stringify(bodyObj);
  const resp = await fetch(path, opts);
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok) throw new Error((data.error || t('err_http') + ' ' + resp.status) + ' — ' + path);
  return data;
}

async function refresh() {
  try {
    STATE = await api('/api/state');
    render();
    showErr('');
  } catch (e) {
    if (/401/.test(e.message)) { document.getElementById('login').hidden = false; return; }
    showErr(e.message);
  }
}

function render() {
  const s = STATE;
  document.getElementById('login').hidden = true;
  document.getElementById('logout').hidden = !s.auth_required;
  document.getElementById('version').textContent = 'v' + s.version;
  renderProfiles(s);
  renderPresetList(s);
  fillTestSelects(s);
}

function renderProfiles(s) {
  let html = '<table><tr><th>' + t('th_profile') + '</th><th>base_url</th><th>model</th><th>min_confidence</th><th>timeout (s)</th><th></th></tr>';
  for (const p of s.profiles) {
    const mark = p.default ? ' *' : '';
    html += '<tr><td>' + esc(p.name + mark) + '</td><td>' + esc(p.base_url) + '</td><td>' + esc(p.model)
      + '</td><td>' + dash(p.min_confidence) + '</td><td>' + dash(p.timeout) + '</td>'
      + '<td><button data-name="' + esc(p.name) + '" onclick="setDefaultProfile(this.dataset.name)">' + t('btn_default') + '</button> '
      + '<button data-name="' + esc(p.name) + '" onclick="editProfile(this.dataset.name)" aria-label="' + esc(t('btn_edit_profile')) + '" title="' + esc(t('btn_edit_profile')) + '">✎</button> '
      + '<button data-name="' + esc(p.name) + '" onclick="deleteProfile(this.dataset.name)" aria-label="' + esc(t('btn_delete_profile')) + '" title="' + esc(t('btn_delete_profile')) + '">✕</button></td></tr>';
  }
  html += '</table>';
  if (s.default_profile) html += '<p class="muted">' + t('default_note') + esc(s.default_profile) + ')</p>';
  document.getElementById('profiles').innerHTML = html;
}

async function setDefaultProfile(name) {
  const p = STATE.profiles.find(x => x.name === name);
  const body = { name, default: true };
  if (p.base_url) body.base_url = p.base_url;
  if (p.model) body.model = p.model;
  if (p.min_confidence != null) body.min_confidence = p.min_confidence;
  if (p.timeout != null) body.timeout = p.timeout;
  try { await api('/api/profiles', 'POST', body); refresh(); } catch (e) { showErr(e.message); }
}

// The profile currently loaded in the form by the edit button. Only then do
// empty min_confidence / timeout fields mean "clear": for a name typed by
// hand, empty fields keep whatever the profile already has.
let editingProfile = null;

function editProfile(name) {
  const p = STATE.profiles.find(x => x.name === name);
  if (!p) return;
  const el = document.getElementById('profile-form').elements;
  el.namedItem('name').value = p.name;
  el.namedItem('base_url').value = p.base_url || '';
  el.namedItem('model').value = p.model || '';
  el.namedItem('min_confidence').value = p.min_confidence != null ? p.min_confidence : '';
  el.namedItem('timeout').value = p.timeout != null ? p.timeout : '';
  el.namedItem('api_key').value = '';
  editingProfile = p.name;
  el.namedItem('base_url').focus();
}

async function deleteProfile(name) {
  try { await api('/api/profiles/' + encodeURIComponent(name), 'DELETE'); refresh(); } catch (e) { showErr(e.message); }
}

document.getElementById('profile-form').addEventListener('submit', async e => {
  e.preventDefault();
  const f = Object.fromEntries(new FormData(e.target).entries());
  const body = { name: f.name };
  if (f.base_url) body.base_url = f.base_url;
  if (f.model) body.model = f.model;
  const editing = f.name === editingProfile;
  if (f.min_confidence !== '' && !Number.isNaN(Number(f.min_confidence))) body.min_confidence = Number(f.min_confidence);
  else if (editing && f.min_confidence === '') body.min_confidence = null;
  if (f.timeout !== '' && !Number.isNaN(Number(f.timeout))) body.timeout = Number(f.timeout);
  else if (editing && f.timeout === '') body.timeout = null;
  if (f.api_key) body.api_key = f.api_key;
  try { await api('/api/profiles', 'POST', body); editingProfile = null; e.target.reset(); refresh(); } catch (err) { showErr(err.message); }
});

function renderPresetList(s) {
  const copies = s.user_copies || [];
  document.getElementById('preset-list').innerHTML = s.presets.map(n =>
    '<span class="chip' + (n === selectedPreset ? ' selected' : '') + '" data-name="' + esc(n) + '" onclick="selectPreset(this.dataset.name)">' + esc(n)
      + (copies.includes(n) ? '<span class="chip-badge">' + esc(t('chip_user')) + '</span>' : '') + '</span>'
  ).join('');
}

function setPresetOrigin(userCopy) {
  const badge = document.getElementById('preset-origin');
  if (userCopy === null) {
    badge.className = 'badge bundled';
    badge.textContent = t('badge_new');
  } else {
    badge.className = 'badge ' + (userCopy ? 'user' : 'bundled');
    badge.textContent = userCopy ? t('badge_user') : t('badge_bundled');
  }
  document.getElementById('preset-delete').disabled = userCopy !== true;
}

async function selectPreset(name) {
  selectedPreset = name;
  try {
    const d = await api('/api/presets/' + encodeURIComponent(name));
    document.getElementById('preset-editor').hidden = false;
    document.getElementById('preset-name').value = d.name;
    document.getElementById('preset-source').value = d.source;
    document.getElementById('preset-parsed').textContent = JSON.stringify(d.preset, null, 2);
    setPresetOrigin(d.user_copy === true);
    renderPresetList(STATE);
  } catch (e) { showErr(e.message); }
}

function resetEditor() {
  selectedPreset = null;
  document.getElementById('preset-editor').hidden = true;
  document.getElementById('preset-name').value = '';
  document.getElementById('preset-source').value = '';
  document.getElementById('preset-parsed').textContent = '';
  setPresetOrigin(null);
}

document.getElementById('preset-new').onclick = () => {
  resetEditor();
  document.getElementById('preset-editor').hidden = false;
  setPresetOrigin(null);
  document.getElementById('preset-name').focus();
};

document.getElementById('preset-save').onclick = async () => {
  const name = document.getElementById('preset-name').value.trim();
  const source = document.getElementById('preset-source').value;
  if (!name) { showErr(t('err_preset_name')); return; }
  try { await api('/api/presets', 'POST', { name, source }); refresh(); selectPreset(name); } catch (e) { showErr(e.message); }
};

document.getElementById('preset-delete').onclick = async () => {
  if (!selectedPreset) return;
  try { await api('/api/presets/' + encodeURIComponent(selectedPreset), 'DELETE'); resetEditor(); refresh(); } catch (e) { showErr(e.message); }
};

function fillTestSelects(s) {
  const sel = document.getElementById('test-preset');
  const current = sel.value;
  sel.innerHTML = s.presets.map(n => '<option value="' + esc(n) + '">' + esc(n) + '</option>').join('');
  if (current && s.presets.includes(current)) sel.value = current; else if (s.presets.length) sel.value = s.presets[0];

  const prof = document.getElementById('test-profile');
  const curp = prof.value;
  prof.innerHTML = '<option value="">' + t('default_option') + '</option>' + s.profiles.map(p => '<option value="' + esc(p.name) + '">' + esc(p.name) + '</option>').join('');
  if (curp && s.profiles.some(p => p.name === curp)) prof.value = curp;

  const text = document.getElementById('test-text');
  if (!text.value.trim()) text.value = exampleText();
}

document.getElementById('test-form').addEventListener('submit', async e => {
  e.preventDefault();
  const body = { preset: document.getElementById('test-preset').value, text: document.getElementById('test-text').value };
  const prof = document.getElementById('test-profile').value;
  if (prof) body.profile = prof;
  body.dry_run = document.getElementById('test-dry-run').checked;
  const vars = {};
  for (const raw of document.getElementById('test-vars').value.split('\n')) {
    const line = raw.trim();
    if (!line) continue;
    const eq = line.indexOf('=');
    if (eq < 1) { showErr(t('err_var') + ' ' + line); return; }
    vars[line.slice(0, eq).trim()] = line.slice(eq + 1);
  }
  if (Object.keys(vars).length) body.vars = vars;
  try { renderTestResult(await api('/api/test', 'POST', body)); showErr(''); } catch (err) { showErr(err.message); }
});

function renderTestResult(r) {
  const out = document.getElementById('test-result');
  if (r.dry_run) {
    out.innerHTML = '<p class="muted">' + t('dryrun_result').replace('{model}', esc(r.model)) + '</p><pre>'
      + esc(JSON.stringify(r.request, null, 2)) + '</pre>';
    return;
  }
  let rows = '';
  for (const id of Object.keys(r.answers)) {
    const a = r.answers[id];
    // noul carries verdict confidence: max(p, 1 - p), so a confident "no"
    // reads as confident, not as a small probability (issue #24).
    const conf = a.confidence != null ? a.confidence : (a.noul != null ? Math.max(a.noul, 1 - a.noul) : a.prob);
    const pct = v => (Number(v) * 100).toFixed(1) + ' %';
    const lvl = (key) => {
      const lv = r.levels && r.levels[id];
      const idx = Number(key);
      if (lv && idx >= 0 && idx < lv.length) {
        if (Number.isInteger(idx)) return lv[idx];
        // Non-integer keys (raw model floats) show the rounded level plus the
        // raw value instead of the bare number (issue #25).
        return lv[Math.min(lv.length - 1, Math.round(idx))] + ' (' + idx.toFixed(2) + ')';
      }
      return String(key);
    };
    const probs = a.probabilities ? Object.entries(a.probabilities).map(([k, v]) => esc(lvl(k)) + ' ' + pct(v)).join(', ') : '';
    // The answer column mirrors the CLI: score shows its level label, choice
    // its picked option, noul its yes/no verdict with verdict confidence,
    // prob its percentage.
    let value;
    if (a.score != null) value = esc(t('word_score') + ': ' + lvl(a.score));
    else if (a.noul != null) value = esc((a.noul >= 0.5 ? t('word_yes') : t('word_no')) + ': ' + pct(Math.max(a.noul, 1 - a.noul)));
    else if (a.prob != null) value = esc(pct(a.prob));
    else value = dash(a.choice);
    // Question instructions live under the id, so the table explains what
    // each question actually asks (issue #26).
    const instr = r.instructions && r.instructions[id];
    const note = instr ? '<div class="muted q-note">' + esc(instr) + '</div>' : '';
    rows += '<tr><td>' + esc(id) + note + '</td><td>' + value + '</td><td>' + (conf != null ? pct(conf) : '—') + '</td><td class="muted">' + probs + '</td></tr>';
  }
  let html = '<p class="muted">' + esc(r.preset) + ' — ' + t('word_model') + ' ' + esc(r.model) + ' — ' + r.elapsed_ms.toFixed(0) + ' ' + t('unit_ms') + '</p>';
  html += '<table><tr><th>' + t('th_question') + '</th><th>' + t('th_answer') + '</th><th>' + t('th_confidence') + '</th><th>' + t('th_probabilities') + '</th></tr>' + rows + '</table>';
  if (r.warnings && r.warnings.length) {
    html += '<ul class="warn">' + r.warnings.map(w => '<li>' + esc(w) + '</li>').join('') + '</ul>';
  }
  out.innerHTML = html;
}

document.getElementById('login-submit').onclick = async () => {
  const token = document.getElementById('login-token').value;
  if (!token) return;
  try { await api('/api/login', 'POST', { token }); refresh(); } catch (e) { showErr(e.message); }
};

document.getElementById('logout').onclick = async () => {
  try { await api('/api/logout', 'POST', {}); document.getElementById('login-token').value = ''; refresh(); } catch (e) { showErr(e.message); }
};

document.getElementById('test-text').value = exampleText();
applyLang();
refresh();