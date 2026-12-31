// Pure formatting helpers for the console test result. Extracted from app.js so
// they can be unit-tested without a DOM (node:test loads this file through
// node:vm). There is no export: the file is inlined into the page script before
// app.js, so these declarations stay global. The translation function is passed
// in by the caller instead of being read from the page scope.

function esc(s) { return String(s).replace(/[<>&"']/g, c => ({ '<': '&lt;', '>': '&gt;', '&': '&amp;', '"': '&quot;', "'": '&#39;' }[c])); }
function dash(v) { return v == null ? '—' : esc(String(v)); }
function pct(v) { return (Number(v) * 100).toFixed(1) + ' %'; }

// Confidence shown for an answer: the model's own confidence when present, else
// noul's verdict confidence max(p, 1 - p) so a confident "no" reads as confident
// rather than as a small probability, else the raw probability (issue #24).
function answerConfidence(a) {
  return a.confidence != null ? a.confidence : (a.noul != null ? Math.max(a.noul, 1 - a.noul) : a.prob);
}

// Level label for a key against the preset's level bands. A non-integer key (a
// raw model float) shows the rounded level plus the raw value (issue #25).
function levelLabel(key, levels, id) {
  const lv = levels && levels[id];
  const idx = Number(key);
  if (lv && idx >= 0 && idx < lv.length) {
    if (Number.isInteger(idx)) return lv[idx];
    return lv[Math.min(lv.length - 1, Math.round(idx))] + ' (' + idx.toFixed(2) + ')';
  }
  return String(key);
}

// One row of the test-result table for a single answer. Mirrors the CLI: score
// shows its level label, choice its picked option, noul its yes/no verdict with
// verdict confidence, prob its percentage. Every user-facing value is escaped,
// so a hostile id, choice, level or instruction cannot inject markup.
// biome-ignore lint/correctness/noUnusedVariables: called from app.js; both files are inlined into the same page script.
function formatAnswerRow(id, a, ctx) {
  const t = ctx.t;
  const conf = answerConfidence(a);
  const probs = a.probabilities
    ? Object.entries(a.probabilities).map(([k, v]) => esc(levelLabel(k, ctx.levels, id)) + ' ' + pct(v)).join(', ')
    : '';
  let value;
  if (a.score != null) value = esc(t('word_score') + ': ' + levelLabel(a.score, ctx.levels, id));
  else if (a.noul != null) value = esc((a.noul >= 0.5 ? t('word_yes') : t('word_no')) + ': ' + pct(Math.max(a.noul, 1 - a.noul)));
  else if (a.prob != null) value = esc(pct(a.prob));
  else value = dash(a.choice);
  const instr = ctx.instructions && ctx.instructions[id];
  const note = instr ? '<div class="muted q-note">' + esc(instr) + '</div>' : '';
  return '<tr><td>' + esc(id) + note + '</td><td>' + value + '</td><td>' + (conf != null ? pct(conf) : '—') + '</td><td class="muted">' + probs + '</td></tr>';
}