// Unit tests for the pure console formatting helpers (src/console/format.js).
// format.js has no export and is inlined into the page script before app.js, so
// the declarations stay global. We load it through node:vm and pull the helpers
// off the context, which keeps the file testable without a DOM.
'use strict';

const test = require('node:test');
const assert = require('node:assert');
const vm = require('node:vm');
const fs = require('node:fs');
const path = require('node:path');

const source = fs.readFileSync(path.join(__dirname, 'format.js'), 'utf8');
const context = vm.createContext({});
vm.runInContext(source, context);
const { esc, dash, pct, answerConfidence, levelLabel, formatAnswerRow } =
  vm.runInContext('({ esc, dash, pct, answerConfidence, levelLabel, formatAnswerRow })', context);

test('esc escapes every HTML-significant character', () => {
  assert.strictEqual(esc('<'), '&lt;');
  assert.strictEqual(esc('>'), '&gt;');
  assert.strictEqual(esc('&'), '&amp;');
  assert.strictEqual(esc('"'), '&quot;');
  assert.strictEqual(esc("'"), '&#39;');
  assert.strictEqual(esc("a<b>&\"c'd"), 'a&lt;b&gt;&amp;&quot;c&#39;d');
  assert.strictEqual(esc('plain'), 'plain');
});

test('dash renders nullish values as an em dash and escapes the rest', () => {
  assert.strictEqual(dash(null), '—');
  assert.strictEqual(dash(undefined), '—');
  assert.strictEqual(dash('x'), 'x');
  assert.strictEqual(dash('<b>'), '&lt;b&gt;');
});

test('pct formats a probability as one-decimal percentage', () => {
  assert.strictEqual(pct(0), '0.0 %');
  assert.strictEqual(pct(0.5), '50.0 %');
  assert.strictEqual(pct(1), '100.0 %');
});

test('answerConfidence prefers confidence, then noul verdict confidence, then prob', () => {
  assert.strictEqual(answerConfidence({ confidence: 0.9, noul: 0.2, prob: 0.1 }), 0.9);
  assert.strictEqual(answerConfidence({ noul: 0.2 }), 0.8); // max(0.2, 1 - 0.2)
  assert.strictEqual(answerConfidence({ noul: 0.7 }), 0.7); // max(0.7, 0.3)
  assert.strictEqual(answerConfidence({ prob: 0.3 }), 0.3);
  assert.strictEqual(answerConfidence({}), undefined);
});

test('levelLabel maps integer keys to bands and annotates raw floats', () => {
  const levels = { q1: ['low', 'mid', 'high'] };
  assert.strictEqual(levelLabel(0, levels, 'q1'), 'low');
  assert.strictEqual(levelLabel(2, levels, 'q1'), 'high');
  assert.strictEqual(levelLabel(1.4, levels, 'q1'), 'mid (1.40)');
  assert.strictEqual(levelLabel('x', levels, 'q1'), 'x'); // non-numeric key
  assert.strictEqual(levelLabel(5, levels, 'q1'), '5'); // out of range
  assert.strictEqual(levelLabel(0, null, 'q1'), '0'); // no levels for this id
});

test('formatAnswerRow renders score, noul and prob answers like the CLI', () => {
  const t = (key) => ({ word_score: 'Score', word_yes: 'Yes', word_no: 'No' }[key]);
  const levels = { s: ['low', 'high'] };
  assert.ok(formatAnswerRow('s', { score: 1 }, { t, levels }).includes('Score: high'));
  assert.ok(formatAnswerRow('s', { noul: 0.8 }, { t }).includes('Yes: 80.0 %'));
  assert.ok(formatAnswerRow('s', { noul: 0.2 }, { t }).includes('No: 80.0 %'));
  assert.ok(formatAnswerRow('s', { prob: 0.42 }, { t }).includes('42.0 %'));
});

test('formatAnswerRow escapes a hostile id, level and instruction', () => {
  const t = (key) => key;
  const id = '<img src=x onerror=alert(1)>';
  const a = { probabilities: { 0: 0.9, '<b>hi</b>': 0.1 } };
  const ctx = {
    t,
    levels: { [id]: ['<i>low</i>', 'mid', 'high'] },
    instructions: { [id]: '<svg onload=alert(3)>' },
  };
  const row = formatAnswerRow(id, a, ctx);
  assert.ok(!row.includes('<img'), 'id must be escaped');
  assert.ok(!row.includes('<svg'), 'instruction must be escaped');
  assert.ok(!row.includes('<b>hi</b>'), 'probability key must be escaped');
  assert.ok(!row.includes('<i>low</i>'), 'level band must be escaped');
  assert.ok(row.includes('&lt;img'), 'escaped id present');
  assert.ok(row.includes('&lt;svg'), 'escaped instruction present');
});

test('formatAnswerRow escapes a hostile choice', () => {
  const t = (key) => key;
  const row = formatAnswerRow('q', { choice: '<script>alert(2)</script>' }, { t });
  assert.ok(!row.includes('<script'), 'choice must be escaped');
  assert.ok(row.includes('&lt;script&gt;'), 'escaped choice present');
});

test('the assembled page script (format.js + app.js) compiles', () => {
  // The page inlines format.js then app.js into a single <script> (the
  // __RONE_FORMAT__ then __RONE_JS__ markers in src/console/index.html). Each
  // file lints cleanly on its own, but a name declared twice across the two,
  // or any syntax slip, breaks the whole console at load — the 0.6.8 failure
  // mode. Compiling the concatenation the way the page assembles it catches
  // what per-file checks cannot see.
  const appSource = fs.readFileSync(path.join(__dirname, 'app.js'), 'utf8');
  new vm.Script(`${source}
${appSource}`);
});