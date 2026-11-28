/* Мок бэкенда для разработки интерфейса без сервера. Подключается из app.js только при file:// или ?mock.
   Подменяет window.fetch и window.EventSource. Флаги в URL: ?mock&unauth даёт 401 на всё.
   Токен сессии в моке: "mock" (любой другой в #s=... даст 401). */
(function () {
  'use strict';
  if (window.__MOCK__) return;
  window.__MOCK__ = true;

  var TOKEN = 'mock';
  var FORCE_401 = /[?&]unauth\b/.test(location.search);
  var BASE = 'https://t.me/';
  var rnd = Math.random;
  function ri(a, b) { return a + Math.floor(rnd() * (b - a + 1)); }
  function pick(a) { return a[Math.floor(rnd() * a.length)]; }
  function now() { return Math.floor(Date.now() / 1000); }
  function clone(o) { return JSON.parse(JSON.stringify(o)); }

  /* ---------- данные ---------- */
  var cfg = {
    generator: {
      mode: 'universal', min_len: 5, max_len: 32,
      universal: { digits: true, underscore: true },
      underscore: 0.3, prefix: '', suffix: '',
      words: ['koshkina', 'radost', 'zvezda', 'okno', 'sever'], words_share: 0.3,
      words_mode: 'seed', tail: { min: 1, max: 6 }
    },
    filter: { max_subs: 10, min_posts: 1 },
    limits: { concurrency: 2, delay_ms: 1000, jitter_pct: 50, max_backoff_s: 600, limit: 0 },
    storage: { persist_misses: true },
    telegram: { enabled: true, chat_id: '123456', token_set: true }
  };
  var tgToken = true; // сам токен в моке не хранится вообще

  function builtinPresets() {
    function mk(name, patch) {
      var c = clone(cfg);
      c.generator = Object.assign(c.generator, patch.generator || {});
      return { name: name, builtin: true, config: { generator: c.generator, filter: { max_subs: 10, min_posts: 1 }, limits: { concurrency: 2, delay_ms: 1000, jitter_pct: 50, max_backoff_s: 600, limit: 0 } } };
    }
    var base = { generator: { mode: 'universal', min_len: 5, max_len: 32, universal: { digits: true, underscore: true }, underscore: 0.3, prefix: '', suffix: '', words: [], words_share: 0, words_mode: 'seed', tail: { min: 1, max: 6 } } };
    return [
      mk('universal', base),
      mk('short-5-6', { generator: Object.assign({}, base.generator, { max_len: 6 }) }),
      mk('pronounceable', { generator: Object.assign({}, base.generator, { mode: 'pronounceable', max_len: 12 }) }),
      mk('words-mix', { generator: Object.assign({}, base.generator, { words: ['koshkina', 'radost', 'zvezda'], words_share: 0.3 }) })
    ];
  }
  var presets = builtinPresets();

  var TITLES = ['Мой маленький канал', 'Test & Co', 'Заметки о кофе', '<img src=x onerror=alert(1)> Попытка XSS', 'Daily \u{1F680} news', 'Рецепты бабушки', 'Python tips', 'Музыка для работы', '"Кавычки" & <теги>', 'Фото с прогулок'];
  var SNIPS = ['hello world 3', 'Сегодня разбираем новую тему', '<script>alert(1)</script> просто текст', 'Первый пост канала', 'Скидки до 50%'];
  function fakeName() {
    var c = 'bcdfghklmnprstvz', v = 'aeiouy', n = '';
    var len = ri(5, 12);
    for (var i = 0; i < len; i++) n += (i % 2 ? pick(v.split('')) : pick(c.split('')));
    if (rnd() < 0.3) n += ri(1, 99);
    return n;
  }
  function fakeFind(ts, src) {
    var name = fakeName();
    var posts = ri(1, 40);
    return { name: name, url: BASE + name, title: pick(TITLES), subs: rnd() < 0.2 ? null : ri(0, 10), posts: posts, last_id: posts, snippet: pick(SNIPS), found_at: ts, sent: rnd() < 0.85, source: src || 'scan' };
  }
  var finds = [];
  (function () {
    var t = now() - 3600 * 5;
    for (var i = 0; i < 137; i++) { t += ri(60, 400); finds.push(fakeFind(t, i < 20 ? 'import' : 'scan')); }
    finds.push({ name: 'null_subs_demo', url: BASE + 'null_subs_demo', title: 'Без счётчика подписчиков', subs: null, posts: 2, last_id: 2, snippet: '', found_at: now() - 100, sent: false, source: 'scan' });
  })();

  var pv429 = {};
  ['preview_gone_demo', 'preview_502_demo', 'preview_429_demo'].forEach(function (n, i) {
    finds.push({ name: n, url: BASE + n, title: 'Демо: ' + n, subs: 3, posts: 2, last_id: 2, snippet: '', found_at: now() - 200 - i, sent: true, source: 'scan' });
  });
  var run = { state: 'idle', started_at: null, checked: 0, hits: 0, misses: 0, failed: 0, limited: 0, backoff_until: null, strikes: 0, seen_size: 154320, send_queue: 0 };
  var ticks = []; // checked за последние 60 тиков
  var acc = 0, runTicks = 0, nextLimitAt = 25;

  var history = [];
  (function () {
    var end = now(); end -= end % 60;
    for (var i = 59; i >= 1; i--) {
      var checked = ri(95, 130);
      history.push({ t: end - i * 60, checked: checked, hits: rnd() < 0.2 ? 1 : 0, limited: i === 33 ? 1 : 0 });
    }
  })();
  function bucket() {
    var t = now(); t -= t % 60;
    var last = history[history.length - 1];
    if (!last || last.t < t) { last = { t: t, checked: 0, hits: 0, limited: 0 }; history.push(last); while (history.length > 60) history.shift(); }
    return last;
  }

  var logs = [], logSeq = 0;
  function addLog(level, msg) {
    logSeq += 1;
    var e = { seq: logSeq, ts: now(), level: level, msg: msg };
    logs.push(e); if (logs.length > 1000) logs.shift();
    emit('log', e);
  }

  function status() {
    var up = run.started_at ? now() - run.started_at : 0;
    var rate = ticks.reduce(function (a, b) { return a + b; }, 0);
    return {
      state: run.state, started_at: run.started_at, uptime_s: up,
      checked: run.checked, hits: run.hits, misses: run.misses, failed: run.failed, limited: run.limited,
      rate_per_min: run.state === 'running' ? rate : 0, hit_rate: run.checked ? run.hits / run.checked : 0,
      backoff_until: run.backoff_until, strikes: run.strikes,
      seen_size: run.seen_size + run.checked, send_queue: run.send_queue, limit: cfg.limits.limit
    };
  }

  /* ---------- SSE ---------- */
  var sources = [], evSeq = 0;
  function emit(type, obj) {
    evSeq += 1;
    var payload = Object.assign({ type: type }, obj);
    var data = JSON.stringify(payload);
    sources.slice().forEach(function (src) { src._dispatch(type, data, evSeq); });
  }
  function MockEventSource(url) {
    var self = this;
    this.url = url; this.readyState = 0; this._h = {};
    var u = new URL(url, 'http://localhost');
    var ok = !FORCE_401 && u.searchParams.get('token') === TOKEN;
    setTimeout(function () {
      if (self.readyState === 2) return;
      if (!ok) { self.readyState = 2; self._fire('error', {}); return; }
      self.readyState = 1; sources.push(self); self._fire('open', {});
    }, 50);
  }
  MockEventSource.prototype.addEventListener = function (t, f) { (this._h[t] = this._h[t] || []).push(f); };
  MockEventSource.prototype.removeEventListener = function (t, f) { this._h[t] = (this._h[t] || []).filter(function (x) { return x !== f; }); };
  MockEventSource.prototype.close = function () {
    this.readyState = 2;
    var i = sources.indexOf(this); if (i >= 0) sources.splice(i, 1);
  };
  MockEventSource.prototype._fire = function (t, ev) { (this._h[t] || []).slice().forEach(function (f) { f(ev); }); };
  MockEventSource.prototype._dispatch = function (t, data, id) { this._fire(t, { type: t, data: data, lastEventId: String(id) }); };
  MockEventSource.CONNECTING = 0; MockEventSource.OPEN = 1; MockEventSource.CLOSED = 2;
  window.EventSource = MockEventSource;

  /* ---------- движок ---------- */
  function setState(s) { run.state = s; emit('state', { state: s }); }

  function tick() {
    if (run.state === 'running') {
      runTicks += 1;
      var l = cfg.limits;
      acc += l.concurrency * 1000 / l.delay_ms * (0.8 + rnd() * 0.4);
      var n = Math.floor(acc); acc -= n;
      if (cfg.limits.limit && run.checked + n > cfg.limits.limit) n = Math.max(0, cfg.limits.limit - run.checked);
      var b = bucket();
      for (var i = 0; i < n; i++) {
        run.checked += 1; b.checked += 1;
        if (rnd() < 0.01) { run.failed += 1; if (rnd() < 0.3) addLog('error', 'Таймаут запроса к t.me'); }
        else if (rnd() < 0.006) {
          var f = fakeFind(now(), 'scan');
          finds.push(f); run.hits += 1; b.hits += 1;
          emit('hit', { find: f });
          addLog('info', 'Найден @' + f.name + ': подписчиков ' + (f.subs == null ? 0 : f.subs) + ', постов ' + f.posts);
          if (cfg.telegram.enabled && tgToken) emit('tg', { ok: true });
        } else run.misses += 1;
      }
      ticks.push(n); if (ticks.length > 60) ticks.shift();
      if (cfg.limits.limit && run.checked >= cfg.limits.limit) { setState('idle'); addLog('info', 'Достигнут лимит проверок'); }
      else if (runTicks >= nextLimitAt) {
        runTicks = 0; nextLimitAt = ri(60, 140);
        var retry = ri(15, 30);
        run.strikes = Math.min(run.strikes + 1, 4); run.limited += 1; bucket().limited += 1;
        var backoff = Math.min(retry * run.strikes, cfg.limits.max_backoff_s);
        run.backoff_until = now() + backoff;
        emit('limited', { retry_after_s: retry, backoff_s: backoff, strikes: run.strikes, until: run.backoff_until });
        addLog('warn', 'HTTP 429, Retry-After ' + retry + ' с, общий backoff ' + backoff + ' с');
        setState('backoff');
      }
    } else if (run.state === 'backoff') {
      ticks.push(0); if (ticks.length > 60) ticks.shift();
      if (now() >= run.backoff_until) { run.backoff_until = null; setState('running'); addLog('info', 'Backoff закончился, поиск продолжен'); }
    }
    emit('stats', status());
  }
  setInterval(tick, 1000);

  /* ---------- валидация ---------- */
  var NAME_RE = /^[a-z0-9_]*$/;
  function validateGen(g, f, pre) {
    pre = pre || 'generator.';
    if (!g || typeof g !== 'object') { f[pre.slice(0, -1)] = 'ожидается объект'; return; }
    if (['universal', 'pronounceable', 'random'].indexOf(g.mode) < 0) f[pre + 'mode'] = 'universal | pronounceable | random';
    if (!Number.isInteger(g.min_len) || g.min_len < 5 || g.min_len > 32) f[pre + 'min_len'] = '5..=32';
    if (!Number.isInteger(g.max_len) || g.max_len < 5 || g.max_len > 32) f[pre + 'max_len'] = '5..=32';
    if (!f[pre + 'min_len'] && !f[pre + 'max_len'] && g.min_len > g.max_len) f[pre + 'min_len'] = 'min_len не может быть больше max_len';
    if (g.words_mode !== undefined && ['seed', 'compose'].indexOf(g.words_mode) < 0) f[pre + 'words_mode'] = 'seed | compose';
    var tl = g.tail || { min: 1, max: 6 };
    if (!Number.isInteger(tl.min) || tl.min < 1 || tl.min > 26) f[pre + 'tail.min'] = '1..=26';
    if (!Number.isInteger(tl.max) || tl.max < 1 || tl.max > 26) f[pre + 'tail.max'] = '1..=26';
    if (!f[pre + 'tail.min'] && !f[pre + 'tail.max'] && tl.min > tl.max) f[pre + 'tail.min'] = 'tail.min не может быть больше tail.max';
    if (typeof g.underscore !== 'number' || g.underscore < 0 || g.underscore > 1) f[pre + 'underscore'] = '0..=1';
    if (typeof g.words_share !== 'number' || g.words_share < 0 || g.words_share > 1) f[pre + 'words_share'] = '0..=1';
    if (typeof g.prefix !== 'string' || !NAME_RE.test(g.prefix) || /^[0-9_]/.test(g.prefix)) f[pre + 'prefix'] = 'a-z0-9_, начинается с буквы';
    if (typeof g.suffix !== 'string' || !NAME_RE.test(g.suffix)) f[pre + 'suffix'] = 'только a-z0-9_';
    if ((g.words || []).length > 50000) f[pre + 'words'] = 'не больше 50000 слов';
    if (!f[pre + 'prefix'] && !f[pre + 'suffix'] && !f[pre + 'max_len'] && (g.prefix.length + g.suffix.length) >= g.max_len) f[pre + 'prefix'] = 'префикс и суффикс не помещаются в max_len';
    if (g.mode === 'universal' && g.universal && !g.universal.digits && !g.universal.underscore && false) f[pre + 'universal'] = '';
  }
  function validateConfig(c) {
    var f = {};
    validateGen(c.generator, f);
    var fl = c.filter || {}, l = c.limits || {};
    if (!Number.isInteger(fl.max_subs) || fl.max_subs < 0) f['filter.max_subs'] = '>= 0';
    if (!Number.isInteger(fl.min_posts) || fl.min_posts < 1) f['filter.min_posts'] = '>= 1';
    if (!Number.isInteger(l.concurrency) || l.concurrency < 1 || l.concurrency > 8) f['limits.concurrency'] = '1..=8';
    if (!Number.isInteger(l.delay_ms) || l.delay_ms < 300) f['limits.delay_ms'] = '>= 300';
    if (!Number.isInteger(l.jitter_pct) || l.jitter_pct < 0 || l.jitter_pct > 100) f['limits.jitter_pct'] = '0..=100';
    if (!Number.isInteger(l.max_backoff_s) || l.max_backoff_s < 15 || l.max_backoff_s > 3600) f['limits.max_backoff_s'] = '15..=3600';
    if (!Number.isInteger(l.limit) || l.limit < 0) f['limits.limit'] = '>= 0 (0 = без лимита)';
    return f;
  }

  /* ---------- генератор предпросмотра ---------- */
  var CONS = 'bcdfghklmnprstvz'.split(''), VOW = 'aeiou'.split('');
  function genName(g) {
    var target = ri(g.min_len, g.max_len);
    var room = Math.max(1, target - g.prefix.length - g.suffix.length);
    var body = '';
    var words = (g.words || []).filter(function (w) { return /^[a-z][a-z0-9]{1,31}$/.test(w); });
    var useWord = words.length > 0 && rnd() < g.words_share;
    if (useWord && g.words_mode !== 'compose') {
      var tl = g.tail || { min: 1, max: 6 };
      var dgs = g.mode === 'universal' ? g.universal.digits : true;
      var tchars = 'abcdefghijklmnopqrstuvwxyz' + (dgs ? '0123456789' : '');
      var tail = '', tn = ri(tl.min, tl.max);
      for (var q = 0; q < tn; q++) tail += tchars[ri(0, tchars.length - 1)];
      return (g.prefix + pick(words) + (rnd() < g.underscore ? '_' : '') + tail + g.suffix).slice(0, g.max_len);
    }
    if (useWord) {
      body = pick(words);
      while (body.length < room) body += (rnd() < 0.5 ? '_' : '') + (rnd() < 0.5 ? pick(words) : ri(1, 99));
    } else if (g.mode === 'pronounceable') {
      while (body.length < room) { body += pick(CONS) + pick(VOW) + (rnd() < 0.3 ? pick(CONS) : ''); if (rnd() < g.underscore * 0.5) body += '_'; }
    } else {
      var al = 'abcdefghijklmnopqrstuvwxyz';
      var dg = g.mode === 'universal' ? g.universal.digits : true;
      var us = g.mode === 'universal' ? g.universal.underscore : false;
      while (body.length < room) {
        var r = rnd();
        if (us && r < 0.08) body += '_';
        else if (dg && r < 0.4) body += String(ri(0, 9));
        else body += al[ri(0, 25)];
      }
    }
    var name = (g.prefix + body.slice(0, room)).replace(/_+/g, '_');
    if (!g.prefix) name = name.replace(/^[^a-z]+/, '');
    if (!name) name = 'a';
    name = (name.replace(/_+$/, '') || 'a') ;
    if (!g.prefix && /^[^a-z]/.test(name)) name = 'a' + name;
    name += g.suffix;
    return name.replace(/__+/g, '_').slice(0, g.max_len);
  }
  function previewStats(names) {
    var tot = names.join('').length || 1;
    var us = names.join('').split('_').length - 1;
    var dg = (names.join('').match(/[0-9]/g) || []).length;
    return { avg_len: +(names.reduce(function (a, n) { return a + n.length; }, 0) / (names.length || 1)).toFixed(1), underscore_share: +(us / tot).toFixed(3), digit_share: +(dg / tot).toFixed(3), words_share: 0 };
  }

  /* ---------- маршруты ---------- */
  function J(status, body) { return { status: status, body: body }; }
  function err(status, code, message, fields) { return J(status, { error: code, message: message, fields: fields || {} }); }
  function sanitizeWords(w) { return (w || []).filter(function (x) { return typeof x === 'string' && /^[a-z][a-z0-9]{1,31}$/.test(x); }); }

  function findsQuery(sp) {
    var q = (sp.get('q') || '').toLowerCase();
    var sort = sp.get('sort') || 'found_at', order = sp.get('order') || 'desc';
    var list = finds.filter(function (f) { return !q || (f.name + ' ' + f.title + ' ' + f.snippet).toLowerCase().indexOf(q) >= 0; });
    list.sort(function (a, b) {
      var x = a[sort], y = b[sort];
      if (x == null) x = 0; if (y == null) y = 0;
      var c = typeof x === 'string' ? x.localeCompare(y) : x - y;
      return order === 'asc' ? c : -c;
    });
    return list;
  }
  function csvEsc(v) { v = v == null ? '' : String(v); return /[",\r\n]/.test(v) ? '"' + v.replace(/"/g, '""') + '"' : v; }

  function tgInfo() { return { enabled: cfg.telegram.enabled, token_set: tgToken, chat_id: cfg.telegram.chat_id, chat_id_set: !!cfg.telegram.chat_id }; }
  function syncCfgTg() { cfg.telegram.token_set = tgToken; }
  function fullCfg() { syncCfgTg(); return clone(cfg); }

  function route(method, path, sp, body) {
    var m;
    if (path === '/api/config' && method === 'GET') return J(200, fullCfg());
    if (path === '/api/config' && method === 'PUT') {
      if (['running', 'backoff', 'stopping'].indexOf(run.state) >= 0) return err(409, 'invalid_state', 'Конфигурацию нельзя менять во время работы');
      var f = validateConfig(body || {});
      if (Object.keys(f).length) return err(422, 'validation', 'Конфигурация не прошла проверку', f);
      cfg.generator = Object.assign({}, body.generator, { words: sanitizeWords(body.generator.words) });
      cfg.filter = body.filter; cfg.limits = body.limits; cfg.storage = body.storage || cfg.storage;
      return J(200, fullCfg());
    }
    if (path === '/api/preview' && method === 'POST') {
      var pf = {};
      validateGen(body && body.generator, pf);
      var count = body && body.count;
      if (!Number.isInteger(count) || count < 1 || count > 200) pf.count = '1..=200';
      if (Object.keys(pf).length) return err(422, 'validation', 'Генератор не прошёл проверку', pf);
      var names = [];
      for (var i = 0; i < count; i++) names.push(genName(body.generator));
      var ps = previewStats(names);
      var ws = sanitizeWords(body.generator.words);
      ps.words_share = ws.length ? +(names.filter(function (n) { return ws.some(function (w) { return n.indexOf(w) >= 0; }); }).length / names.length).toFixed(2) : 0;
      return J(200, { names: names, stats: ps });
    }
    if (path === '/api/status' && method === 'GET') return J(200, status());
    if (path === '/api/stats/history' && method === 'GET') { bucket(); return J(200, history.slice(-60)); }
    if ((m = /^\/api\/run\/(start|pause|resume|stop)$/.exec(path)) && method === 'POST') {
      var a = m[1], st = run.state;
      var okFrom = { start: ['idle'], pause: ['running', 'backoff'], resume: ['paused'], stop: ['running', 'paused', 'backoff'] };
      if (okFrom[a].indexOf(st) < 0) return err(409, 'invalid_state', 'Действие «' + a + '» недоступно в состоянии ' + st);
      if (a === 'start') {
        run.checked = run.hits = run.misses = run.failed = run.limited = run.strikes = 0; run.backoff_until = null;
        run.started_at = now(); ticks = []; acc = 0; runTicks = 0; nextLimitAt = 25;
        setState('running'); addLog('info', 'Поиск запущен');
      } else if (a === 'pause') { setState('paused'); addLog('info', 'Пауза'); }
      else if (a === 'resume') { setState('running'); addLog('info', 'Поиск продолжен'); }
      else {
        setState('stopping'); addLog('info', 'Остановка…');
        setTimeout(function () { run.backoff_until = null; setState('idle'); addLog('info', 'Поиск остановлен'); }, 800);
      }
      return J(200, status());
    }
    if (path === '/api/log' && method === 'GET') {
      var since = parseInt(sp.get('since') || '0', 10) || 0;
      return J(200, logs.filter(function (e) { return e.seq > since; }));
    }
    if (path === '/api/finds' && method === 'GET') {
      var list = findsQuery(sp);
      var off = Math.max(0, parseInt(sp.get('offset') || '0', 10) || 0);
      var lim = Math.min(500, Math.max(1, parseInt(sp.get('limit') || '50', 10) || 50));
      return J(200, { total: list.length, items: list.slice(off, off + lim) });
    }
    if (path === '/api/finds/export' && method === 'GET') {
      var fmt = sp.get('format') || 'csv', rows = findsQuery(sp);
      var keys = ['name', 'url', 'title', 'subs', 'posts', 'last_id', 'snippet', 'found_at', 'sent', 'source'];
      var text = fmt === 'json' ? JSON.stringify(rows, null, 2)
        : '﻿' + keys.join(',') + '\r\n' + rows.map(function (r) { return keys.map(function (k) { return csvEsc(r[k]); }).join(','); }).join('\r\n') + '\r\n';
      return { status: 200, raw: text, type: fmt === 'json' ? 'application/json; charset=utf-8' : 'text/csv; charset=utf-8',
        extra: { 'Content-Disposition': 'attachment; filename="finds-' + now() + '.' + fmt + '"' } };
    }
    if ((m = /^\/api\/finds\/([^/]+)\/preview$/.exec(path)) && method === 'GET') {
      var pvn = decodeURIComponent(m[1]);
      var pvf = finds.filter(function (x) { return x.name === pvn; })[0];
      if (!pvf) return err(404, 'not_found', 'Канал не найден среди находок');
      var plim = parseInt(sp.get('limit') || '10', 10);
      if (!(plim >= 1 && plim <= 20)) return err(422, 'validation', 'limit 1..=20', { limit: '1..=20' });
      if (pvn === 'preview_gone_demo') return err(410, 'preview_unavailable', 'Канал больше не публичный');
      if (pvn === 'preview_502_demo') return err(502, 'upstream_error', 'Ошибка ответа t.me');
      if (pvn === 'preview_429_demo') {
        var t0 = pv429[pvn];
        if (t0 && Date.now() - t0 >= 5000) { delete pv429[pvn]; t0 = 0; }
        else if (!t0) { pv429[pvn] = t0 = Date.now(); }
        if (t0) return J(429,{ error: 'rate_limited', message: 'Пауза t.me', fields: {}, retry_after_s: 5 });
      }
      var posts = [], pid = pvf.last_id || 20, kinds = ['photo', 'video', 'roundvideo', 'voice', 'document', 'sticker', 'poll', 'link'];
      for (var pi = 0; pi < plim; pi++) {
        var svc = pi === plim - 1 && plim < 20 || pi === 19;
        posts.push({ id: Math.max(1, pid - pi), date: pi === 3 ? null : new Date((now() - pi * 5400) * 1000).toISOString().replace(/\.\d+Z$/, '+00:00'),
          text: svc ? 'Channel created' : (pi % 4 === 2 ? '' : pick(SNIPS) + '\n<b>строка ' + pi + '</b> & ещё'),
          views: pi % 5 === 1 ? null : (pi % 2 ? '1.2K' : String(ri(10, 900))),
          media: svc || pi % 3 ? [] : [kinds[pi % kinds.length], kinds[(pi + 3) % kinds.length]], service: svc });
      }
      function mi(id, kind, thumb, w, hh, d) { return { id: id, kind: kind, thumb_id: thumb, width: w, height: hh, duration: d }; }
      if (posts[0]) { posts[0].media_items = [mi('ph00000000000001', 'photo', null, 640, 400, null), mi('ph00000000000002', 'photo', null, 400, 600, null), mi('ph00000000000003', 'photo', null, null, null, null)]; posts[0].media = ['photo']; }
      if (posts[1]) posts[1].media_items = [mi('vid0000000000001', 'video', 'thm0000000000001', 640, 360, '0:12')];
      if (posts[2]) posts[2].media_items = [mi('rnd0000000000001', 'roundvideo', 'thm0000000000002', 240, 240, '0:05')];
      if (posts[3]) posts[3].media_items = [mi('vid0000000000002', 'video', null, null, null, '1:05:30')];
      if (posts[4]) posts[4].media_items = [mi('dead000000000001', 'photo', null, 640, 400, null), mi('big0000000000001', 'photo', null, 640, 400, null),
        mi('fmt0000000000001', 'photo', null, 640, 400, null), mi('rl00000000000001', 'photo', null, 640, 400, null), mi('bad0000000000001', 'photo', null, 640, 400, null), mi('nf00000000000001', 'photo', null, 640, 400, null)];
      return J(200, { name: pvf.name, url: pvf.url, title: pvf.title, description: pvf.subs == null ? null : 'Описание канала: <i>не html</i> & «кавычки»', subs: pvf.subs, fetched_at: now(), posts: posts });
    }
    if ((m = /^\/api\/media\/([^/]+)$/.exec(path)) && method === 'GET') {
      var mid = decodeURIComponent(m[1]);
      if (mid.indexOf('dead') === 0) return err(404, 'media_expired', 'Ссылка на медиа устарела');
      if (mid.indexOf('nf00') === 0) return err(404, 'not_found', 'Медиа не найдено');
      if (mid.indexOf('big0') === 0) return err(413, 'too_large', 'Файл слишком большой');
      if (mid.indexOf('fmt0') === 0) return err(415, 'unsupported_media', 'Тип не поддерживается');
      if (mid.indexOf('bad0') === 0) return err(502, 'upstream_error', 'Ошибка CDN');
      if (mid.indexOf('rl00') === 0) {
        var r0 = pv429[mid];
        if (r0 && Date.now() - r0 >= 5000) { delete pv429[mid]; r0 = 0; }
        else if (!r0) { pv429[mid] = r0 = Date.now(); }
        if (r0) return J(429, { error: 'rate_limited', message: 'Пауза CDN', fields: {}, retry_after_s: 5 });
      }
      return { status: 200, media: mid };
    }
    if ((m = /^\/api\/finds\/([^/]+)\/resend$/.exec(path)) && method === 'POST') {
      var nm = decodeURIComponent(m[1]);
      var fd = finds.filter(function (x) { return x.name === nm; })[0];
      if (!fd) return err(404, 'not_found', 'Находка не найдена');
      if (!tgToken || !cfg.telegram.enabled) return J(200, { ok: false, error: 'Telegram не настроен' });
      if (nm.length % 5 === 0) return J(200, { ok: false, error: 'Bot API 403: Forbidden: bot was blocked' });
      fd.sent = true; return J(200, { ok: true });
    }
    if ((m = /^\/api\/finds\/([^/]+)$/.exec(path)) && method === 'DELETE') {
      var dn = decodeURIComponent(m[1]);
      var idx = finds.findIndex(function (x) { return x.name === dn; });
      if (idx < 0) return err(404, 'not_found', 'Находка не найдена');
      finds.splice(idx, 1); return J(204, null);
    }
    if (path === '/api/presets' && method === 'GET') return J(200, clone(presets));
    if ((m = /^\/api\/presets\/([^/]+)\/apply$/.exec(path)) && method === 'POST') {
      var pn = decodeURIComponent(m[1]);
      var pr = presets.filter(function (x) { return x.name === pn; })[0];
      if (!pr) return err(404, 'not_found', 'Пресет не найден');
      if (['running', 'backoff', 'stopping'].indexOf(run.state) >= 0) return err(409, 'invalid_state', 'Нельзя применять пресет во время работы');
      cfg.generator = clone(pr.config.generator); cfg.filter = clone(pr.config.filter); cfg.limits = clone(pr.config.limits);
      return J(200, fullCfg());
    }
    if ((m = /^\/api\/presets\/([^/]+)$/.exec(path))) {
      var name = decodeURIComponent(m[1]);
      var cur = presets.filter(function (x) { return x.name === name; })[0];
      if (method === 'PUT') {
        if (!/^[a-z0-9_-]{1,40}$/.test(name)) return err(422, 'validation', 'Недопустимое имя пресета', { name: '[a-z0-9_-]{1,40}' });
        if (cur && cur.builtin) return err(409, 'invalid_state', 'Встроенный пресет нельзя изменить');
        var pc = body && body.config, pf2 = {};
        if (!pc) return err(422, 'validation', 'Нет config', { config: 'обязательное поле' });
        pf2 = validateConfig(Object.assign({ storage: {} }, pc));
        if (Object.keys(pf2).length) return err(422, 'validation', 'Пресет не прошёл проверку', pf2);
        var rec = { name: name, builtin: false, config: { generator: pc.generator, filter: pc.filter, limits: pc.limits } };
        if (cur) presets[presets.indexOf(cur)] = rec; else presets.push(rec);
        return J(200, clone(rec));
      }
      if (method === 'DELETE') {
        if (!cur) return err(404, 'not_found', 'Пресет не найден');
        if (cur.builtin) return err(409, 'invalid_state', 'Встроенный пресет нельзя удалить');
        presets.splice(presets.indexOf(cur), 1); return J(204, null);
      }
    }
    if (path === '/api/telegram' && method === 'GET') return J(200, tgInfo());
    if (path === '/api/telegram' && method === 'PUT') {
      var b = body || {}, tf = {};
      if (b.token != null && !/^\d{5,}:[A-Za-z0-9_-]{30,}$/.test(b.token)) tf.token = 'Неверный формат токена (ожидается 123456:AA…, не короче 30 символов после двоеточия)';
      if (b.chat_id != null && b.chat_id !== '' && !/^-?\d+$|^@[A-Za-z0-9_]{5,}$/.test(b.chat_id)) tf.chat_id = 'Число или @username';
      if (Object.keys(tf).length) return err(422, 'validation', 'Настройки Telegram не прошли проверку', tf);
      if (b.clear_token) tgToken = false;
      else if (b.token) tgToken = true;
      if (b.chat_id != null) cfg.telegram.chat_id = b.chat_id;
      if (typeof b.enabled === 'boolean') cfg.telegram.enabled = b.enabled;
      return J(200, tgInfo());
    }
    if (path === '/api/telegram/test' && method === 'POST') {
      if (!tgToken) return J(200, { ok: false, error: 'Bot API 401: Unauthorized' });
      if (!cfg.telegram.chat_id || cfg.telegram.chat_id === '0') return J(200, { ok: false, error: 'Bot API 400: Bad Request: chat not found' });
      emit('tg', { ok: true });
      return J(200, { ok: true });
    }
    return err(404, 'not_found', 'Маршрут не найден: ' + method + ' ' + path);
  }

  /* ---------- fetch ---------- */
  var realFetch = window.fetch ? window.fetch.bind(window) : null;
  window.fetch = function (input, init) {
    init = init || {};
    var url = new URL(typeof input === 'string' ? input : input.url, 'http://localhost');
    var path = url.pathname;
    if (path.indexOf('/api/') !== 0) {
      if (realFetch) return realFetch(input, init);
      return Promise.reject(new TypeError('mock: not an API path'));
    }
    var method = (init.method || 'GET').toUpperCase();
    var hd = init.headers || {};
    var auth = hd.Authorization || hd.authorization;
    var qTok = (path === '/api/finds/export' || path === '/api/events') && url.searchParams.get('token') === TOKEN;
    var res;
    if (FORCE_401 || (auth !== 'Bearer ' + TOKEN && !qTok)) res = err(401, 'unauthorized', 'Нужен токен сессии');
    else {
      var body = null;
      if (init.body != null) {
        try { body = JSON.parse(init.body); } catch (e) { body = undefined; }
        if (body === undefined) res = err(400, 'bad_json', 'Тело запроса не JSON');
      }
      if (!res) {
        if (init.body != null && init.body.length > 2 * 1024 * 1024) res = err(413, 'too_large', 'Тело запроса больше 2 МБ');
        else res = route(method, path, url.searchParams, body);
      }
    }
    return new Promise(function (resolve) {
      setTimeout(function () {
        if (res.media) {
          makeMedia(res.media).then(function (b) {
            resolve(new Response(b, { status: 200, headers: { 'Content-Type': b.type, 'Content-Disposition': 'inline', 'X-Content-Type-Options': 'nosniff' } }));
          }, function () {
            resolve(new Response(JSON.stringify({ error: 'unsupported_media', message: 'Мок: видео-заглушка не поддерживается браузером', fields: {} }), { status: 415, headers: { 'Content-Type': 'application/json; charset=utf-8' } }));
          });
        } else if (res.raw != null) {
          resolve(new Response(res.raw, { status: res.status, headers: Object.assign({ 'Content-Type': res.type }, res.extra || {}) }));
        } else if (res.status === 204) {
          resolve(new Response(null, { status: 204 }));
        } else {
          resolve(new Response(JSON.stringify(res.body), { status: res.status, headers: { 'Content-Type': 'application/json; charset=utf-8' } }));
        }
      }, res.media ? 400 : ri(40, 120));
    });
  };

  /* ---------- генерация медиа на лету ---------- */
  var mediaCache = {};
  var DIMS = { ph00000000000002: [400, 600], thm0000000000001: [640, 360], thm0000000000002: [240, 240] };
  function hue(id) { var s = 0; for (var i = 0; i < id.length; i++) s = (s * 31 + id.charCodeAt(i)) % 360; return s; }
  function drawFrame(c, id, n) {
    var x = c.getContext('2d'), w = c.width, hh = c.height;
    var g = x.createLinearGradient(0, 0, w, hh);
    g.addColorStop(0, 'hsl(' + hue(id) + ',70%,45%)'); g.addColorStop(1, 'hsl(' + (hue(id) + 60) % 360 + ',70%,25%)');
    x.fillStyle = g; x.fillRect(0, 0, w, hh);
    x.fillStyle = '#fff'; x.font = 'bold ' + Math.round(w / 14) + 'px sans-serif'; x.textAlign = 'center';
    x.fillText(id, w / 2, hh / 2);
    if (n != null) { x.beginPath(); x.arc(w / 2 + Math.cos(n / 3) * w / 4, hh * 0.75, 12, 0, 7); x.fill(); }
  }
  function makeImage(id) {
    return new Promise(function (resolve) {
      var d = DIMS[id] || [640, 400];
      var c = document.createElement('canvas'); c.width = d[0]; c.height = d[1];
      drawFrame(c, id);
      c.toBlob(function (b) { resolve(b); }, 'image/png');
    });
  }
  function makeVideo(id) {
    return new Promise(function (resolve, reject) {
      try {
        var c = document.createElement('canvas'); c.width = id.indexOf('rnd') === 0 ? 240 : 320; c.height = id.indexOf('rnd') === 0 ? 240 : 180;
        var rec = new MediaRecorder(c.captureStream(15), { mimeType: 'video/webm' });
        var chunks = [], n = 0;
        rec.ondataavailable = function (e) { if (e.data.size) chunks.push(e.data); };
        rec.onstop = function () { resolve(new Blob(chunks, { type: 'video/webm' })); };
        drawFrame(c, id, 0); rec.start();
        var iv = setInterval(function () { n += 1; drawFrame(c, id, n); if (n > 20) { clearInterval(iv); rec.stop(); } }, 66);
      } catch (e) { reject(e); }
    });
  }
  function makeMedia(id) {
    if (!mediaCache[id]) mediaCache[id] = (id.indexOf('vid') === 0 || id.indexOf('rnd') === 0) ? makeVideo(id) : makeImage(id);
    return mediaCache[id];
  }

  addLog('info', 'Мок запущен: данные фейковые');
})();
