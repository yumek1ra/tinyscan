/* Tinyscan: веб-интерфейс. Чистый JS, без библиотек.
   Все строки от Telegram вставляются только через textContent / createElement. */
(function () {
  'use strict';

  var SVG_NS = 'http:' + '//www.w3.org/2000/svg';
  var MOCK = location.protocol === 'file:' || /[?&]mock(?:[=&]|$)/.test(location.search);
  var enc = encodeURIComponent;

  /* ====================== DOM-помощники ====================== */
  var PROP_KEYS = { value: 1, checked: 1, disabled: 1, hidden: 1, selected: 1, readOnly: 1 };

  function append(parent, kids) {
    kids.forEach(function (k) {
      if (k == null || k === false) return;
      if (Array.isArray(k)) append(parent, k);
      else parent.appendChild(typeof k === 'object' ? k : document.createTextNode(String(k)));
    });
  }

  function h(tag, props) {
    var e = document.createElement(tag);
    if (props) {
      Object.keys(props).forEach(function (k) {
        var v = props[k];
        if (v == null || k === 'style') return;
        if (k === 'class') e.className = v;
        else if (k === 'text') e.textContent = v;
        else if (k === 'on') Object.keys(v).forEach(function (ev) { e.addEventListener(ev, v[ev]); });
        else if (PROP_KEYS[k]) e[k] = v;
        else if (v !== false) e.setAttribute(k, v === true ? '' : String(v));
      });
    }
    append(e, Array.prototype.slice.call(arguments, 2));
    return e;
  }

  function s(tag, attrs) {
    var e = document.createElementNS(SVG_NS, tag);
    if (attrs) Object.keys(attrs).forEach(function (k) { e.setAttribute(k, String(attrs[k])); });
    append(e, Array.prototype.slice.call(arguments, 2));
    return e;
  }

  var uidN = 0;
  function uid(p) { uidN += 1; return (p || 'id') + uidN; }
  function clone(o) { return JSON.parse(JSON.stringify(o)); }
  function getPath(o, p) { return p.split('.').reduce(function (a, k) { return a == null ? a : a[k]; }, o); }
  function setPath(o, p, v) {
    var ks = p.split('.'); var last = ks.pop();
    var t = ks.reduce(function (a, k) { return a[k]; }, o);
    t[last] = v;
  }
  function debounce(fn, ms) {
    var t = null;
    var d = function () { var a = arguments; clearTimeout(t); t = setTimeout(function () { fn.apply(null, a); }, ms); };
    d.cancel = function () { clearTimeout(t); };
    return d;
  }

  /* ====================== форматирование ====================== */
  var nf = new Intl.NumberFormat('ru-RU', { maximumFractionDigits: 3 });
  function fmtInt(n) { return n == null ? '—' : new Intl.NumberFormat('ru-RU').format(Math.round(n)); }
  function fmtNum(n, d) { return n == null ? '—' : new Intl.NumberFormat('ru-RU', { maximumFractionDigits: d == null ? 1 : d }).format(n); }
  function fmtPct(x) { return x == null ? '—' : nf.format(x * 100) + '%'; }
  function fmtDur(sec) {
    if (sec == null) return '—';
    sec = Math.max(0, Math.floor(sec));
    var hh = Math.floor(sec / 3600), mm = Math.floor((sec % 3600) / 60), ss = sec % 60;
    var p2 = function (n) { return String(n).padStart(2, '0'); };
    if (hh) return hh + 'ч ' + p2(mm) + 'м ' + p2(ss) + 'с';
    if (mm) return mm + 'м ' + p2(ss) + 'с';
    return ss + 'с';
  }
  function fmtClock(ts) { return new Date(ts * 1000).toLocaleTimeString('ru-RU'); }
  function fmtDate(ts) { return new Date(ts * 1000).toLocaleString('ru-RU', { dateStyle: 'short', timeStyle: 'short' }); }
  var STATE_LABEL = { idle: 'Остановлен', running: 'Работает', paused: 'Пауза', backoff: 'Лимит (backoff)', stopping: 'Останавливается' };
  function nowSec() { return Math.floor(Date.now() / 1000); }

  /* ====================== состояние ====================== */
  var S = {
    token: null,
    status: null,
    history: [],
    prev: null,
    recent: [],
    limits: [],
    logs: [],
    lastTg: null,
    view: null,
    es: null,
    connected: false
  };

  /* ====================== уведомления ====================== */
  function toast(msg, kind, action) {
    var box = document.getElementById('toasts');
    var t = h('div', { class: 'toast ' + (kind || '') }, h('span', { text: msg }));
    if (action) {
      var ab = h('button', { type: 'button', class: 'btn small', text: action.label });
      ab.addEventListener('click', function () { action.fn(ab); if (t.parentNode) t.parentNode.removeChild(t); });
      t.appendChild(' '); t.appendChild(ab);
    }
    box.appendChild(t);
    while (box.children.length > 4) box.removeChild(box.firstChild);
    setTimeout(function () { if (t.parentNode) t.parentNode.removeChild(t); }, kind === 'err' ? 8000 : 4500);
  }

  /* ====================== сессия и API ====================== */
  function initToken() {
    var m = /[#&]s=([^&]+)/.exec(location.hash);
    try {
      if (m) {
        S.token = decodeURIComponent(m[1]);
        sessionStorage.setItem('tsc.token', S.token);
        history.replaceState(null, '', location.pathname + location.search + '#/dashboard');
      } else {
        S.token = sessionStorage.getItem('tsc.token');
      }
    } catch (e) {
      if (m) S.token = decodeURIComponent(m[1]);
    }
    if (!S.token && MOCK) S.token = 'mock';
  }

  function showUnauth() {
    document.getElementById('unauth').hidden = false;
    document.getElementById('view').hidden = true;
    document.getElementById('nav').hidden = true;
    if (S.es) { S.es.close(); S.es = null; }
    setConn(false);
  }

  function api(method, path, body) {
    var headers = { Authorization: 'Bearer ' + S.token };
    var opts = { method: method, headers: headers };
    if (body !== undefined) {
      headers['Content-Type'] = 'application/json; charset=utf-8';
      opts.body = JSON.stringify(body);
    }
    return window.fetch(path, opts).then(function (res) {
      if (res.status === 401) {
        showUnauth();
        throw { status: 401, error: 'unauthorized', message: 'Сессия недействительна', fields: {} };
      }
      if (res.status === 204) return null;
      return res.json().catch(function () { return null; }).then(function (data) {
        if (!res.ok) {
          throw {
            status: res.status,
            error: data && data.error,
            retry_after_s: data && data.retry_after_s,
            message: (data && data.message) || ('Ошибка ' + res.status),
            fields: (data && data.fields) || {}
          };
        }
        return data;
      });
    }, function () {
      throw { status: 0, error: 'network', message: 'Нет связи с сервером', fields: {} };
    });
  }

  function errText(e) { return (e && e.message) || 'Неизвестная ошибка'; }
  function report(e) { if (e && e.status !== 401) toast(errText(e), 'err'); }

  /* ====================== SSE ====================== */
  function setConn(ok) {
    S.connected = ok;
    var d = document.getElementById('conn-dot');
    d.className = 'dot ' + (ok ? 'ok' : 'bad');
    d.setAttribute('aria-label', 'Связь с сервером: ' + (ok ? 'есть' : 'нет'));
    d.title = ok ? 'Связь есть' : 'Нет связи, идёт переподключение';
  }

  function connectEvents() {
    if (S.es) S.es.close();
    var es = new window.EventSource('/api/events?token=' + enc(S.token));
    S.es = es;
    es.addEventListener('open', function () {
      var again = S.hadOpen;
      S.hadOpen = true;
      setConn(true);
      if (again) resync();
    });
    es.addEventListener('error', function () {
      setConn(false);
      if (es.readyState === 2) {
        api('GET', '/api/status').then(function () {}, function () {});
      }
    });
    ['stats', 'hit', 'limited', 'state', 'tg', 'log', 'resync'].forEach(function (type) {
      es.addEventListener(type, function (ev) {
        var data = null;
        try { data = JSON.parse(ev.data); } catch (e) { return; }
        handleEvent(type, data);
      });
    });
  }

  function resync() {
    S.prev = null;
    return Promise.all([refreshStatus(), refreshHistory()]);
  }

  function handleEvent(type, ev) {
    var v = S.view;
    if (type === 'stats') {
      var st = Object.assign({}, ev); delete st.type;
      accumulate(st);
      setStatus(st);
    } else if (type === 'state') {
      if (S.status) { S.status = Object.assign({}, S.status, { state: ev.state }); setStatus(S.status); }
    } else if (type === 'hit') {
      S.recent.unshift(ev.find);
      S.recent.length = Math.min(S.recent.length, 10);
      toast('Найден канал @' + ev.find.name, 'ok', { label: 'Просмотр', fn: function (b) { openPreview(ev.find.name, b); } });
      if (v && v.onHit) v.onHit(ev.find);
    } else if (type === 'limited') {
      S.limits.unshift({ ts: nowSec(), retry_after_s: ev.retry_after_s, backoff_s: ev.backoff_s, strikes: ev.strikes, until: ev.until });
      S.limits.length = Math.min(S.limits.length, 200);
      if (S.status) S.status = Object.assign({}, S.status, { state: 'backoff', backoff_until: ev.until, strikes: ev.strikes });
      toast('Лимит 429: пауза ' + ev.backoff_s + ' с', 'warn');
      if (S.status) setStatus(S.status);
      if (v && v.onLimited) v.onLimited(ev);
    } else if (type === 'tg') {
      S.lastTg = { ok: ev.ok, error: ev.error, ts: nowSec() };
      if (!ev.ok) toast('Telegram: ' + (ev.error || 'ошибка отправки'), 'err');
      if (v && v.onTg) v.onTg(S.lastTg);
    } else if (type === 'log') {
      pushLog(ev);
      if (v && v.onLog) v.onLog(ev);
    } else if (type === 'resync') {
      resync();
    }
  }

  function pushLog(e) {
    var last = S.logs.length ? S.logs[S.logs.length - 1].seq : 0;
    if (e.seq <= last) return;
    S.logs.push({ seq: e.seq, ts: e.ts, level: e.level, msg: e.msg });
    if (S.logs.length > 1000) S.logs.shift();
  }

  /* ====================== статус и история ====================== */
  function setStatus(st) {
    S.status = st;
    var pill = document.getElementById('state-pill');
    pill.className = 'pill ' + st.state;
    pill.textContent = STATE_LABEL[st.state] || st.state;
    if (S.view && S.view.onStatus) S.view.onStatus(st);
  }

  function refreshStatus() {
    return api('GET', '/api/status').then(setStatus, report);
  }

  function refreshHistory() {
    return api('GET', '/api/stats/history').then(function (a) {
      S.history = a || [];
      if (S.view && S.view.onHistory) S.view.onHistory();
    }, report);
  }

  function accumulate(st) {
    var t = nowSec(); t -= t % 60;
    var last = S.history[S.history.length - 1];
    if (!last || last.t < t) {
      last = { t: t, checked: 0, hits: 0, limited: 0 };
      S.history.push(last);
      while (S.history.length > 61) S.history.shift();
    }
    if (S.prev) {
      ['checked', 'hits', 'limited'].forEach(function (k) {
        var d = st[k] - S.prev[k];
        if (d > 0) last[k] += d;
      });
    }
    S.prev = { checked: st.checked, hits: st.hits, limited: st.limited };
  }

  /* ====================== роутер ====================== */
  var ROUTES = {};
  function currentRoute() {
    var m = /^#\/([a-z]+)/.exec(location.hash);
    return m && ROUTES[m[1]] ? m[1] : 'dashboard';
  }

  function teardown() {
    closePreview(true);
    if (!S.view) return;
    S.view.timers.forEach(clearInterval);
    S.view.disposers.forEach(function (f) { try { f(); } catch (e) { /* ignore */ } });
    S.view = null;
  }

  function route() {
    teardown();
    var name = currentRoute();
    var root = document.getElementById('view');
    Array.prototype.forEach.call(document.querySelectorAll('#nav a'), function (a) {
      if (a.dataset.route === name) a.setAttribute('aria-current', 'page');
      else a.removeAttribute('aria-current');
    });
    root.replaceChildren();
    S.view = { name: name, timers: [], disposers: [] };
    ROUTES[name](root, S.view);
    document.title = 'Tinyscan';
  }

  function every(view, fn, ms) { view.timers.push(setInterval(fn, ms)); }

  /* ====================== общие виджеты ====================== */
  function confirmButton(label, armedLabel, onConfirm, cls, ariaLabel) {
    var armed = false, timer = null;
    var b = h('button', { type: 'button', class: 'btn ' + (cls || 'danger'), text: label, 'aria-label': ariaLabel || label });
    function reset() { armed = false; b.textContent = label; b.classList.remove('armed'); b.setAttribute('aria-label', ariaLabel || label); }
    b.addEventListener('click', function () {
      if (!armed) {
        armed = true; b.textContent = armedLabel; b.classList.add('armed');
        b.setAttribute('aria-label', armedLabel);
        timer = setTimeout(reset, 3500);
      } else {
        clearTimeout(timer); reset(); onConfirm();
      }
    });
    b.addEventListener('blur', function () { clearTimeout(timer); reset(); });
    return b;
  }

  function tmeUrl(f) {
    var u = String(f.url || '');
    return /^https:\/\/t\.me\/[A-Za-z0-9_]+$/.test(u) ? u : 'https://t.me/' + enc(f.name);
  }
  function findLink(f) {
    return h('a', { class: 'chan', href: tmeUrl(f), target: '_blank', rel: 'noopener noreferrer', text: '@' + f.name });
  }

  /* ---------- боковая панель предпросмотра канала ---------- */
  var MEDIA_LABEL = { photo: 'фото', video: 'видео', roundvideo: 'кружок', voice: 'голосовое', document: 'файл', sticker: 'стикер', poll: 'опрос', link: 'ссылка' };
  var PV = null;
  function setInert(on) {
    ['view', 'nav'].forEach(function (id) { var n = document.getElementById(id); if (n) n.inert = on; });
  }

  /* ---------- медиа в предпросмотре: fetch с Bearer -> Blob -> blob: URL ---------- */
  function getAuto() { try { return localStorage.getItem('tsc.pvAuto') === '1'; } catch (e) { return false; } }
  function setAuto(v) { try { localStorage.setItem('tsc.pvAuto', v ? '1' : '0'); } catch (e) { /* ignore */ } }
  function fmtDuration(d) {
    if (typeof d === 'number' && isFinite(d) && d > 0) {
      var sec = Math.round(d);
      return Math.floor(sec / 60) + ':' + String(sec % 60).padStart(2, '0');
    }
    if (typeof d === 'string' && /^\d{1,2}(:\d{2}){1,2}$/.test(d) && d.length <= 12) return d;
    return '';
  }

  function releaseMedia(p) {
    p.gen += 1;
    p.queue.forEach(function (j) { j.reject({ aborted: true }); });
    p.queue = [];
    p.ctrls.forEach(function (c) { c.abort(); });
    p.ctrls = [];
    p.timers.forEach(clearInterval);
    p.timers = [];
    p.urls.forEach(function (u) { URL.revokeObjectURL(u); });
    p.urls = [];
    p.pending = [];
  }

  function fetchMedia(p, id, expect) {
    return new Promise(function (resolve, reject) {
      p.queue.push({ id: id, expect: expect, resolve: resolve, reject: reject });
      pumpMedia(p);
    });
  }

  function pumpMedia(p) {
    while (p.active < 3 && p.queue.length) {
      (function (job) {
        var ac = new AbortController();
        p.active += 1; p.ctrls.push(ac);
        window.fetch('/api/media/' + enc(job.id), { headers: { Authorization: 'Bearer ' + S.token }, signal: ac.signal })
          .then(function (res) {
            if (res.status === 401) { showUnauth(); throw { status: 401, message: 'Сессия недействительна' }; }
            if (!res.ok) {
              return res.json().catch(function () { return null; }).then(function (d) {
                throw { status: res.status, error: d && d.error, message: (d && d.message) || ('Ошибка ' + res.status), retry_after_s: d && d.retry_after_s };
              });
            }
            return res.blob();
          })
          .then(function (blob) {
            if (ac.signal.aborted) throw { name: 'AbortError' };
            if (blob.type.indexOf(job.expect + '/') !== 0 || /svg/i.test(blob.type)) throw { status: 415, error: 'unsupported_media', message: 'Неподдерживаемый тип файла' };
            var url = URL.createObjectURL(blob);
            p.urls.push(url);
            job.resolve({ url: url, type: blob.type });
          })
          .catch(function (e) {
            if (e && e.name === 'AbortError') job.reject({ aborted: true });
            else if (e && e.status !== undefined) job.reject(e);
            else job.reject({ status: 0, message: 'Нет связи с сервером' });
          })
          .then(function () {
            p.active -= 1;
            p.ctrls = p.ctrls.filter(function (c) { return c !== ac; });
            pumpMedia(p);
          });
      })(p.queue.shift());
    }
  }

  function mediaItem(p, it, post) {
    var gen = p.gen;
    var isVid = it.kind !== 'photo';
    var box = h('div', { class: 'pvm ' + it.kind });
    var ar = it.width > 0 && it.height > 0 ? it.width + ' / ' + it.height : (it.kind === 'roundvideo' ? '1 / 1' : '16 / 9');
    box.style.setProperty('--ar', ar);
    var name = it.kind === 'photo' ? 'Фото' : it.kind === 'roundvideo' ? 'Кружок' : 'Видео';
    var label = name + (fmtDuration(it.duration) ? ' · ' + fmtDuration(it.duration) : '') + (it.width > 0 && it.height > 0 ? ' · ' + it.width + '×' + it.height : '');
    var stage = h('div', { class: 'pvm-stage' }, h('span', { text: label }));
    var msg = h('div', { class: 'pvm-msg', role: 'status', 'aria-live': 'polite' });
    var actions = h('div', { class: 'pvm-actions' });
    box.append(stage, msg, actions);
    var thumbLoaded = false;
    var alt = name + ' из поста #' + post.id;

    function live() { return gen === p.gen && PV === p; }
    function setActions(list) {
      actions.replaceChildren();
      list.forEach(function (a) {
        var b = h('button', { type: 'button', class: 'btn small', text: a[0], 'aria-label': a[0] + ': ' + alt });
        b.addEventListener('click', a[1]);
        actions.appendChild(b);
      });
    }
    function showImg(url) {
      var img = h('img', { class: 'pvm-img', src: url, alt: alt });
      img.addEventListener('error', function () { msg.className = 'pvm-msg err'; msg.textContent = 'Браузер не смог показать изображение.'; });
      stage.classList.add('loaded');
      stage.replaceChildren(img);
    }
    function handleErr(e, retry) {
      msg.className = 'pvm-msg err';
      var again = [['Повторить', retry]];
      if (e.status === 404 && (e.error === 'media_expired' || e.error === 'not_found')) {
        msg.textContent = 'Ссылка на медиа устарела.';
        setActions([['Обновить предпросмотр', function () { p.reload(); }]]);
      } else if (e.status === 404 || e.status === 410) {
        msg.textContent = 'Файл больше недоступен.'; setActions([]);
      } else if (e.status === 413) {
        msg.textContent = 'Файл слишком большой (фото до 8 МБ, видео до 30 МБ).'; setActions([]);
      } else if (e.status === 415) {
        msg.textContent = 'Формат файла не поддерживается.'; setActions([]);
      } else if (e.status === 429) {
        var left = Math.max(1, Math.ceil(Number(e.retry_after_s) || 5));
        setActions([]);
        var tick = function () {
          if (!live()) return;
          if (left > 0) msg.textContent = 'Пауза CDN Telegram (429). Повторить через ' + left + ' с.';
          else { clearInterval(t); msg.textContent = 'Пауза закончилась.'; setActions(again); }
        };
        var t = setInterval(function () { left -= 1; tick(); }, 1000);
        p.timers.push(t);
        tick();
      } else if (e.status === 502 || e.status === 504) {
        msg.textContent = 'Не удалось загрузить файл с серверов Telegram.'; setActions(again);
      } else if (e.status === 0) {
        msg.textContent = 'Нет связи с сервером.'; setActions(again);
      } else { msg.textContent = errText(e); setActions(again); }
    }
    function run(id, expect, busy, ok, retry) {
      msg.className = 'pvm-msg'; msg.textContent = busy;
      Array.prototype.forEach.call(actions.querySelectorAll('button'), function (b) { b.disabled = true; });
      fetchMedia(p, id, expect).then(function (r) {
        if (!live()) return;
        msg.textContent = ''; ok(r);
      }, function (e) {
        if (e.aborted || !live()) return;
        handleErr(e, retry);
      });
    }

    function loadPhoto() { run(it.id, 'image', 'Загрузка фото…', function (r) { showImg(r.url); setActions([]); }, loadPhoto); }
    function loadThumb() {
      run(it.thumb_id, 'image', 'Загрузка превью…', function (r) {
        thumbLoaded = r.url; showImg(r.url); setActions([['Воспроизвести', loadVideo]]);
      }, loadThumb);
    }
    function loadVideo() {
      run(it.id, 'video', 'Загрузка видео…', function (r) {
        var v = h('video', { class: 'pvm-video', controls: true, playsinline: true, preload: 'metadata', 'aria-label': alt, src: r.url });
        if (thumbLoaded) v.poster = thumbLoaded;
        v.addEventListener('error', function () {
          msg.className = 'pvm-msg err'; msg.textContent = 'Браузер не смог воспроизвести видео.'; setActions([['Повторить', loadVideo]]);
        });
        stage.classList.add('loaded');
        stage.replaceChildren(v);
        setActions([]);
        try { var pr = v.play(); if (pr && pr.catch) pr.catch(function () { /* автозапуск запрещён: есть controls */ }); } catch (e) { /* ignore */ }
      }, loadVideo);
    }

    if (!isVid) {
      setActions([['Показать фото', loadPhoto]]);
      p.pending.push(function () { if (live() && stage.querySelector('img') == null && !msg.textContent) loadPhoto(); });
      if (p.auto) loadPhoto();
    } else {
      setActions(it.thumb_id ? [['Показать превью', loadThumb], ['Воспроизвести', loadVideo]] : [['Воспроизвести', loadVideo]]);
    }
    return box;
  }

  function closePreview(silent) {
    if (!PV) return;
    var p = PV; PV = null;
    releaseMedia(p);
    clearInterval(p.timer); p.seq += 1;
    document.removeEventListener('keydown', p.onKey);
    setInert(false);
    if (p.root.parentNode) p.root.parentNode.removeChild(p.root);
    if (!silent && p.opener && document.body.contains(p.opener)) p.opener.focus();
  }

  function previewButton(name, cls) {
    var b = h('button', { type: 'button', class: 'btn small ' + (cls || ''), text: 'Просмотр', 'aria-label': 'Просмотр канала ' + name });
    b.addEventListener('click', function () { openPreview(name, b); });
    return b;
  }

  function openPreview(name, opener) {
    closePreview(true);
    var p = { name: name, opener: opener, limit: 10, seq: 0, timer: null, root: null, onKey: null,
      gen: 0, urls: [], ctrls: [], queue: [], active: 0, timers: [], pending: [], auto: getAuto(), reload: null };
    var autoInp = h('input', { type: 'checkbox', checked: p.auto });
    autoInp.addEventListener('change', function () {
      p.auto = autoInp.checked; setAuto(p.auto);
      if (p.auto) { var q = p.pending.slice(); p.pending = []; q.forEach(function (f) { f(); }); }
    });
    PV = p;
    var titleId = uid('pvt');
    var closeBtn = h('button', { type: 'button', class: 'btn small', text: 'Закрыть' });
    var refreshBtn = h('button', { type: 'button', class: 'btn small', text: 'Обновить' });
    var moreBtn = h('button', { type: 'button', class: 'btn small', text: 'Ещё посты' });
    var status = h('div', { class: 'pvp-status', role: 'status', 'aria-live': 'polite' });
    var content = h('div', { class: 'pvp-content' });
    var dlg = h('aside', { class: 'pvp', role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': titleId },
      h('div', { class: 'pvp-head' }, h('h2', { id: titleId, text: '@' + name }), h('div', { class: 'row' }, refreshBtn, closeBtn)),
      status,
      h('label', { class: 'check pvp-auto' }, autoInp, h('span', { text: 'Загружать фото автоматически' })),
      content, h('div', { class: 'pvp-foot' }, moreBtn));
    var backdrop = h('div', { class: 'pvp-backdrop' }, dlg);
    p.root = backdrop;
    backdrop.addEventListener('mousedown', function (e) { if (e.target === backdrop) closePreview(); });
    closeBtn.addEventListener('click', function () { closePreview(); });
    refreshBtn.addEventListener('click', function () { load(); });
    moreBtn.addEventListener('click', function () { p.limit = Math.min(20, p.limit + 10); load(); });
    p.onKey = function (e) {
      if (e.key === 'Escape') { e.preventDefault(); closePreview(); return; }
      if (e.key !== 'Tab') return;
      var f = Array.prototype.filter.call(dlg.querySelectorAll('button, a[href]'), function (n) { return !n.disabled; });
      if (!f.length) { e.preventDefault(); return; }
      var first = f[0], last = f[f.length - 1];
      if (!dlg.contains(document.activeElement)) { e.preventDefault(); first.focus(); }
      else if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last.focus(); }
      else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first.focus(); }
    };
    document.addEventListener('keydown', p.onKey);
    document.body.appendChild(backdrop);
    setInert(true);
    closeBtn.focus();

    function renderPost(po) {
      var meta = h('div', { class: 'pvp-meta' }, h('span', { class: 'mono', text: '#' + po.id }));
      if (po.date) {
        var d = new Date(po.date);
        if (!isNaN(d.getTime())) meta.appendChild(h('span', { text: d.toLocaleString('ru-RU', { dateStyle: 'short', timeStyle: 'short' }) }));
      }
      if (po.views) meta.appendChild(h('span', { text: po.views + ' просм.' }));
      if (po.service) meta.appendChild(h('span', { class: 'badge', text: 'служебное' }));
      (po.media || []).forEach(function (m) { meta.appendChild(h('span', { class: 'badge', text: MEDIA_LABEL[m] || m })); });
      return h('li', { class: 'pvp-post' + (po.service ? ' svc' : '') }, meta,
        po.text ? h('div', { class: 'pvp-text', text: po.text }) : null,
        (po.media_items || []).map(function (it) { return mediaItem(p, it, po); }));
    }

    function render(r) {
      releaseMedia(p);
      content.replaceChildren();
      var info = h('div', { class: 'pvp-info' },
        h('div', { class: 'row' }, findLink({ name: r.name, url: r.url }),
          h('span', { class: 'badge', text: (r.subs == null ? 'подписчиков нет данных' : fmtInt(r.subs) + ' подп.') })),
        r.title ? h('div', { class: 'pvp-title', text: r.title }) : null,
        h('div', { class: r.description ? 'pvp-desc' : 'pvp-desc muted', text: r.description || 'Описания нет' }),
        r.fetched_at ? h('div', { class: 'hint', text: 'Загружено ' + fmtClock(r.fetched_at) }) : null);
      var posts = r.posts || [];
      var list = h('ul', { class: 'pvp-posts' });
      posts.forEach(function (po) { list.appendChild(renderPost(po)); });
      content.append(info, posts.length ? list : h('p', { class: 'empty', text: 'Постов нет' }));
      moreBtn.disabled = p.limit >= 20 || posts.length < p.limit;
    }

    function errMessage(e) {
      if (e.status === 404) return 'Канала нет в находках (возможно, его удалили).';
      if (e.status === 410) return 'Канал больше не публичный или удалён: предпросмотр недоступен.';
      if (e.status === 502) return 'Не удалось получить страницу с t.me. Попробуйте позже.';
      if (e.status === 0) return 'Нет связи с сервером.';
      return errText(e);
    }

    function load() {
      var my = ++p.seq;
      clearInterval(p.timer);
      refreshBtn.disabled = true; moreBtn.disabled = true;
      status.textContent = 'Загрузка…';
      api('GET', '/api/finds/' + enc(name) + '/preview?limit=' + p.limit).then(function (r) {
        if (my !== p.seq) return;
        status.textContent = ''; refreshBtn.disabled = false;
        render(r);
      }, function (e) {
        if (my !== p.seq || e.status === 401) return;
        refreshBtn.disabled = false;
        releaseMedia(p);
        content.replaceChildren();
        if (e.status === 429) {
          var left = Math.max(1, Math.ceil(Number(e.retry_after_s) || 5));
          var msg = h('p', { class: 'warnbox', text: '' });
          var retry = h('button', { type: 'button', class: 'btn', text: 'Повторить', hidden: true });
          retry.addEventListener('click', function () { load(); });
          content.append(msg, retry);
          status.textContent = 'Telegram временно ограничил запросы.';
          var tick = function () {
            if (left > 0) { msg.textContent = 'Идёт пауза t.me (429). Повторить можно через ' + left + ' с.'; }
            else { clearInterval(p.timer); msg.textContent = 'Пауза закончилась.'; retry.hidden = false; retry.focus(); }
          };
          tick();
          p.timer = setInterval(function () { left -= 1; tick(); }, 1000);
        } else {
          status.textContent = '';
          content.appendChild(h('p', { class: 'errbox', role: 'alert', text: errMessage(e) }));
        }
      });
    }
    p.reload = load;
    load();
  }

  function tile(label, cls) {
    var val = h('div', { class: 'tile-value', text: '—' });
    var sub = h('div', { class: 'tile-sub' });
    var el = h('div', { class: 'tile ' + (cls || '') }, h('div', { class: 'tile-label', text: label }), val, sub);
    return { el: el, set: function (v, sb) { val.textContent = v; sub.textContent = sb || ''; } };
  }

  /* ====================== график ====================== */
  function niceMax(v) {
    if (!(v > 0)) return 10;
    var p = Math.pow(10, Math.floor(Math.log10(v)));
    var f = v / p;
    return (f <= 1 ? 1 : f <= 2 ? 2 : f <= 5 ? 5 : 10) * p;
  }

  function drawChart(host, hist) {
    var W = Math.max(host.clientWidth || 600, 280), H = 230;
    var m = { l: 46, r: 48, t: 14, b: 28 };
    var pw = W - m.l - m.r, ph = H - m.t - m.b;
    var end = nowSec(); end -= end % 60;
    var map = {};
    hist.forEach(function (b) { map[b.t] = b; });
    var slots = [];
    for (var i = 59; i >= 0; i--) {
      var t = end - i * 60;
      slots.push(map[t] || { t: t, checked: 0, hits: 0, limited: 0 });
    }
    var maxC = niceMax(Math.max.apply(null, slots.map(function (b) { return b.checked; }).concat([1])));
    var rates = slots.map(function (b) { return b.checked ? b.hits / b.checked * 100 : null; });
    var maxR = niceMax(Math.max.apply(null, rates.map(function (r) { return r || 0; }).concat([0.01])));
    var sw = pw / 60;
    var svg = s('svg', { viewBox: '0 0 ' + W + ' ' + H, width: W, height: H, role: 'img',
      'aria-label': 'График за 60 минут: проверок в минуту (столбцы) и hit-rate (линия)' });
    var k, y;
    for (k = 0; k <= 4; k++) {
      y = m.t + ph * (1 - k / 4);
      svg.appendChild(s('line', { class: 'ch-grid', x1: m.l, x2: W - m.r, y1: y, y2: y }));
      svg.appendChild(s('text', { class: 'ch-axis', x: m.l - 6, y: y + 4, 'text-anchor': 'end' }, fmtInt(maxC * k / 4)));
      svg.appendChild(s('text', { class: 'ch-axis', x: W - m.r + 6, y: y + 4 }, nf.format(+(maxR * k / 4).toFixed(3)) + '%'));
    }
    var path = '', pen = false, dots = [];
    slots.forEach(function (b, idx) {
      var x = m.l + idx * sw;
      var bh = b.checked / maxC * ph;
      var tip = fmtClock(b.t) + ': проверок ' + b.checked + ', находок ' + b.hits + ', лимитов ' + b.limited;
      if (b.checked > 0) svg.appendChild(s('rect', { class: 'ch-bar', x: x + 0.75, y: m.t + ph - bh, width: Math.max(sw - 1.5, 1), height: bh }));
      if (b.limited > 0) {
        var cx = x + sw / 2, by = m.t + ph;
        svg.appendChild(s('polygon', { class: 'ch-lim', points: (cx - 4) + ',' + by + ' ' + (cx + 4) + ',' + by + ' ' + cx + ',' + (by - 8) }));
      }
      if (rates[idx] != null) {
        var ry = m.t + ph - rates[idx] / maxR * ph, rx = x + sw / 2;
        path += (pen ? 'L' : 'M') + rx.toFixed(1) + ' ' + ry.toFixed(1) + ' ';
        pen = true;
        if (b.hits > 0) dots.push([rx, ry]);
      } else { pen = false; }
      svg.appendChild(s('rect', { class: 'ch-hover', x: x, y: m.t, width: sw, height: ph }, s('title', null, tip)));
    });
    if (path) svg.appendChild(s('path', { class: 'ch-line', d: path }));
    dots.forEach(function (d) { svg.appendChild(s('circle', { class: 'ch-dot', cx: d[0], cy: d[1], r: 3.5 })); });
    svg.appendChild(s('text', { class: 'ch-axis', x: m.l, y: H - 8 }, '−60 мин'));
    svg.appendChild(s('text', { class: 'ch-axis', x: m.l + pw / 2, y: H - 8, 'text-anchor': 'middle' }, '−30 мин'));
    svg.appendChild(s('text', { class: 'ch-axis', x: W - m.r, y: H - 8, 'text-anchor': 'end' }, 'сейчас'));
    host.replaceChildren(svg);
  }

  /* ====================== экран: панель ====================== */
  ROUTES.dashboard = function (root, view) {
    var tState = tile('Состояние', 'accent'), tChecked = tile('Проверено'), tHits = tile('Находки', 'accent'),
        tRate = tile('Hit-rate'), tSpeed = tile('Скорость'), tUp = tile('Время работы');
    var kv = {};
    var kvEl = h('dl', { class: 'kv' });
    [['misses', 'Промахи'], ['failed', 'Ошибки запросов'], ['limited', 'Ответов 429'], ['strikes', 'Strikes'],
     ['seen_size', 'Уже проверено (seen)'], ['send_queue', 'Очередь отправки'], ['limit', 'Лимит проверок']].forEach(function (p) {
      var dd = h('dd', { text: '—' });
      kv[p[0]] = dd;
      kvEl.appendChild(h('div', null, h('dt', { text: p[1] }), dd));
    });

    var bStart = h('button', { type: 'button', class: 'btn primary', text: 'Старт' });
    var bPause = h('button', { type: 'button', class: 'btn', text: 'Пауза' });
    var bStop = h('button', { type: 'button', class: 'btn danger', text: 'Стоп' });
    var busy = false;

    function act(path) {
      busy = true; updateControls(S.status);
      api('POST', path).then(function (st) { setStatus(st); }, report).then(function () { busy = false; updateControls(S.status); });
    }
    bStart.addEventListener('click', function () { act('/api/run/start'); });
    bStop.addEventListener('click', function () { act('/api/run/stop'); });
    bPause.addEventListener('click', function () {
      act(S.status && S.status.state === 'paused' ? '/api/run/resume' : '/api/run/pause');
    });

    function updateControls(st) {
      var state = st ? st.state : null;
      bStart.disabled = busy || state !== 'idle';
      bPause.disabled = busy || !(state === 'running' || state === 'backoff' || state === 'paused');
      bPause.textContent = state === 'paused' ? 'Продолжить' : 'Пауза';
      bStop.disabled = busy || !(state === 'running' || state === 'backoff' || state === 'paused');
    }

    var banner = h('div', { class: 'banner', role: 'status', hidden: true });
    var bannerCount = h('span', { class: 'count' });
    var bannerText = h('span');
    banner.append(h('strong', { text: '429' }), bannerText, bannerCount);

    function updateBanner() {
      var st = S.status;
      var until = st && st.backoff_until;
      var active = st && (st.state === 'backoff' || (until && until > nowSec()));
      if (!active) { banner.hidden = true; return; }
      var left = until ? Math.max(0, until - nowSec()) : 0;
      bannerText.textContent = 'Telegram ограничил частоту запросов. Поиск ждёт общий backoff' +
        (st.strikes ? ' (подряд: ' + st.strikes + ')' : '') + '.';
      bannerCount.textContent = until ? 'ещё ' + left + ' с' : '';
      banner.hidden = false;
    }

    var chartHost = h('div', { class: 'chart-host' });
    var recentList = h('ul', { class: 'recent' });
    function renderRecent() {
      recentList.replaceChildren();
      if (!S.recent.length) { recentList.appendChild(h('li', { class: 'empty', text: 'Находок пока нет' })); return; }
      S.recent.forEach(function (f) {
        recentList.appendChild(h('li', null,
          findLink(f),
          h('span', { text: f.title || '' }),
          h('span', { class: 'badge', text: (f.subs == null ? 0 : f.subs) + ' подп.' }),
          h('span', { class: 'badge', text: f.posts + ' постов' }),
          h('span', { class: 't', text: fmtDate(f.found_at) })));
      });
    }

    function paint(st) {
      if (!st) return;
      tState.set(STATE_LABEL[st.state] || st.state, st.limit ? 'до ' + fmtInt(st.limit) + ' проверок' : 'без лимита');
      tChecked.set(fmtInt(st.checked));
      tHits.set(fmtInt(st.hits));
      tRate.set(fmtPct(st.hit_rate), 'находок / проверок');
      tSpeed.set(fmtNum(st.rate_per_min, 0), 'проверок в минуту');
      tUp.set(fmtDur(st.uptime_s));
      kv.misses.textContent = fmtInt(st.misses);
      kv.failed.textContent = fmtInt(st.failed);
      kv.limited.textContent = fmtInt(st.limited);
      kv.strikes.textContent = fmtInt(st.strikes);
      kv.seen_size.textContent = fmtInt(st.seen_size);
      kv.send_queue.textContent = fmtInt(st.send_queue);
      kv.limit.textContent = st.limit ? fmtInt(st.limit) : '∞';
      updateControls(st);
      updateBanner();
      drawChart(chartHost, S.history);
    }

    root.append(
      h('div', { class: 'page-head' }, h('h1', { text: 'Панель' }), h('div', { class: 'row' }, bStart, bPause, bStop)),
      banner,
      h('div', { class: 'tiles' }, tState.el, tChecked.el, tHits.el, tRate.el, tSpeed.el, tUp.el),
      h('section', { class: 'card', 'aria-label': 'График за 60 минут' },
        h('h2', { text: 'Скорость и hit-rate за 60 минут' }), chartHost,
        h('div', { class: 'legend' }, h('span', { text: 'проверок в минуту' }), h('span', { class: 'l-line', text: 'hit-rate' }), h('span', { class: 'l-lim', text: 'ответ 429' }))),
      h('section', { class: 'card' }, h('h2', { text: 'Счётчики' }), kvEl),
      h('section', { class: 'card' }, h('h2', { text: 'Последние находки' }), recentList));

    view.onStatus = paint;
    view.onHistory = function () { drawChart(chartHost, S.history); };
    view.onHit = renderRecent;
    view.onLimited = updateBanner;
    every(view, function () {
      updateBanner();
    }, 1000);
    if (window.ResizeObserver) {
      var ro = new window.ResizeObserver(debounce(function () { drawChart(chartHost, S.history); }, 100));
      ro.observe(chartHost);
      view.disposers.push(function () { ro.disconnect(); });
    }

    updateControls(S.status);
    paint(S.status);
    renderRecent();
    drawChart(chartHost, S.history);
    api('GET', '/api/finds?limit=10&sort=found_at&order=desc').then(function (r) {
      S.recent = r.items || []; renderRecent();
    }, report);
    refreshStatus();
    refreshHistory();
  };

  /* ====================== экран: генератор ====================== */
  var WORD_RE = /^[a-z][a-z0-9]{1,31}$/;
  function parseWords(text) {
    var words = [], rejected = 0;
    text.split(/[\s,;]+/).forEach(function (raw) {
      if (!raw) return;
      var w = raw.toLowerCase();
      if (WORD_RE.test(w)) words.push(w); else rejected += 1;
    });
    return { words: words, rejected: rejected };
  }

  ROUTES.generator = function (root, view) {
    var cfg = null, g = null;
    var E = { save: {}, preview: {} };
    var pvSeq = 0;
    var presets = [];
    var form = h('div', { class: 'gen-col' });
    var side = h('div', { class: 'gen-col gen-side' });
    var summary = h('div', { class: 'errbox', role: 'alert', hidden: true });
    var saveBtn = h('button', { type: 'button', class: 'btn primary', text: 'Сохранить' });
    var resetBtn = h('button', { type: 'button', class: 'btn', text: 'Отменить изменения' });
    var saveHint = h('span', { class: 'hint' });
    var wordsTa = null, wordsCount = null;

    root.append(
      h('div', { class: 'page-head' }, h('h1', { text: 'Генератор' })),
      h('div', { class: 'gen-layout' }, form, side),
      h('div', { class: 'savebar' }, saveBtn, resetBtn, saveHint, summary));

    /* ---- ошибки полей ---- */
    function allErrors() { return Object.assign({}, E.preview, E.save); }
    function renderErrors() {
      Array.prototype.forEach.call(root.querySelectorAll('.invalid'), function (n) { n.classList.remove('invalid'); n.removeAttribute('aria-invalid'); });
      Array.prototype.forEach.call(root.querySelectorAll('.field-error'), function (n) { n.textContent = ''; });
      var errs = allErrors(), unmatched = [];
      var nodes = Array.prototype.slice.call(root.querySelectorAll('[data-field]'));
      Object.keys(errs).forEach(function (key) {
        var hit = nodes.filter(function (n) { return n.dataset.field === key; });
        if (!hit.length) { unmatched.push(key + ': ' + errs[key]); return; }
        hit.forEach(function (n) {
          n.classList.add('invalid'); n.setAttribute('aria-invalid', 'true');
          var wrap = n.closest('.field');
          var ep = wrap && wrap.querySelector('.field-error');
          if (ep) { ep.textContent = (ep.textContent ? ep.textContent + '; ' : '') + errs[key]; n.setAttribute('aria-describedby', ep.id); }
        });
      });
      summary.hidden = !unmatched.length;
      summary.textContent = unmatched.join(' · ');
    }
    function fieldChanged(key) {
      delete E.save[key]; delete E.preview[key];
      renderErrors();
      dirty();
      schedulePreview();
    }
    function dirty() { /* кнопка «Сохранить» зависит только от состояния запуска */ }

    /* ---- конструкторы полей ---- */
    function field(label, control, hint, forId) {
      var errId = uid('err');
      return h('div', { class: 'field' },
        h('label', { for: forId || control.id, text: label }),
        control,
        hint ? h('p', { class: 'hint', text: hint }) : null,
        h('p', { class: 'field-error', id: errId, role: 'alert' }));
    }
    function numField(label, path, o, hint) {
      var id = uid('n');
      var inp = h('input', { type: 'number', id: id, min: o.min, max: o.max, step: o.step || 1, inputmode: 'decimal', 'data-field': path });
      inp.value = getPath(g, path);
      inp.addEventListener('input', function () {
        if (inp.value === '') return;
        var v = Number(inp.value);
        if (!isFinite(v)) return;
        setPath(g, path, v);
        fieldChanged(path);
        if (path.indexOf('limits.') === 0) updateRiskWarn();
      });
      inp.addEventListener('blur', function () { inp.value = getPath(g, path); });
      return field(label, inp, hint);
    }
    function textField(label, path, hint, o) {
      var id = uid('t');
      var inp = h('input', { type: 'text', id: id, autocomplete: 'off', spellcheck: 'false', maxlength: (o && o.maxlength) || 64, 'data-field': path, placeholder: (o && o.placeholder) || '' });
      inp.value = getPath(g, path) || '';
      inp.addEventListener('input', function () { setPath(g, path, inp.value.trim().toLowerCase()); fieldChanged(path); });
      return field(label, inp, hint);
    }
    function switchField(label, path, hint) {
      var inp = h('input', { type: 'checkbox', 'data-field': path });
      inp.checked = !!getPath(g, path);
      inp.addEventListener('change', function () { setPath(g, path, inp.checked); fieldChanged(path); });
      var wrap = h('div', { class: 'field' },
        h('label', { class: 'check' }, inp, h('span', { text: label })),
        hint ? h('p', { class: 'hint', text: hint }) : null,
        h('p', { class: 'field-error', id: uid('err'), role: 'alert' }));
      return wrap;
    }
    function rangeField(label, path, hint) {
      var id = uid('r');
      var out = h('output', { class: 'dual-out', for: id });
      var inp = h('input', { type: 'range', id: id, min: 0, max: 1, step: 0.05, 'data-field': path });
      inp.value = getPath(g, path);
      function paint() { out.textContent = nf.format(Math.round(inp.value * 100)) + '%'; }
      inp.addEventListener('input', function () { setPath(g, path, Number(inp.value)); paint(); fieldChanged(path); });
      paint();
      var wrap = field(label, h('div', { class: 'row' }, h('div', { class: 'grow' }, inp), out), hint, id);
      return wrap;
    }
    function lengthField() {
      var lo = h('input', { type: 'range', min: 5, max: 32, step: 1, 'aria-label': 'Минимальная длина имени', 'data-field': 'generator.min_len' });
      var hi = h('input', { type: 'range', min: 5, max: 32, step: 1, 'aria-label': 'Максимальная длина имени', 'data-field': 'generator.max_len' });
      var fill = h('div', { class: 'dual-fill' });
      var out = h('output', { class: 'dual-out' });
      var dual = h('div', { class: 'dual' }, h('div', { class: 'dual-track' }, fill), lo, hi);
      lo.value = g.generator.min_len; hi.value = g.generator.max_len;
      function paint() {
        var a = +lo.value, b = +hi.value;
        dual.style.setProperty('--lo', ((a - 5) / 27 * 100) + '%');
        dual.style.setProperty('--hi', ((b - 5) / 27 * 100) + '%');
        lo.classList.toggle('top', a >= 28);
        out.textContent = a + ' – ' + b;
      }
      lo.addEventListener('input', function () {
        if (+lo.value > +hi.value) lo.value = hi.value;
        g.generator.min_len = +lo.value; paint(); fieldChanged('generator.min_len');
      });
      hi.addEventListener('input', function () {
        if (+hi.value < +lo.value) hi.value = lo.value;
        g.generator.max_len = +hi.value; paint(); fieldChanged('generator.max_len');
      });
      paint();
      return h('div', { class: 'field' },
        h('div', { class: 'lbl', text: 'Длина имени (5–32)' }),
        h('div', { class: 'row' }, h('div', { class: 'grow' }, dual), out),
        h('p', { class: 'field-error', id: uid('err'), role: 'alert' }));
    }

    var riskWarn = h('p', { class: 'warnbox', role: 'status', hidden: true });
    function updateRiskWarn() {
      var l = g.limits;
      var risky = l.concurrency > 2 || l.delay_ms < 1000 || l.jitter_pct < 20;
      riskWarn.hidden = !risky;
      riskWarn.textContent = risky ? 'Значения агрессивнее умолчаний (параллельность 2, пауза 1000 мс): выше риск ответов 429 и блокировки IP.' : '';
    }

    function updateWordsCount() {
      var r = parseWords(wordsTa.value);
      wordsCount.textContent = 'Принято: ' + fmtInt(r.words.length) + ' · Отброшено: ' + fmtInt(r.rejected) +
        (r.words.length > 50000 ? ' · максимум 50 000 слов' : '');
      wordsCount.className = 'hint' + (r.words.length > 50000 ? ' errbox' : '');
    }

    function buildGen() {
      var gen = clone(g.generator);
      gen.words = wordsTa ? parseWords(wordsTa.value).words : gen.words;
      return gen;
    }
    function buildConfig() {
      var c = clone(g);
      c.generator = buildGen();
      return c;
    }

    /* ---- форма ---- */
    function buildForm() {
      form.replaceChildren();
      var underscoreRow, universalRow;

      var modeSel = h('select', { id: uid('m'), 'data-field': 'generator.mode' },
        h('option', { value: 'universal', text: 'Универсальный (a-z, 0-9, _)' }),
        h('option', { value: 'pronounceable', text: 'Произносимый' }),
        h('option', { value: 'random', text: 'Случайный' }));
      modeSel.value = g.generator.mode;
      modeSel.addEventListener('change', function () {
        g.generator.mode = modeSel.value; syncMode(); fieldChanged('generator.mode');
      });
      if (!g.generator.words_mode) g.generator.words_mode = 'seed';
      if (!g.generator.tail) g.generator.tail = { min: 1, max: 6 };
      var tailRow;
      function syncMode() {
        universalRow.hidden = g.generator.mode !== 'universal';
        underscoreRow.hidden = g.generator.mode === 'universal' && g.generator.words_mode !== 'seed';
        tailRow.hidden = g.generator.words_mode !== 'seed';
      }
      var wmSel = h('select', { id: uid('wm'), 'data-field': 'generator.words_mode' },
        h('option', { value: 'seed', text: 'Слово + случайный хвост' }),
        h('option', { value: 'compose', text: 'Слова целиком' }));
      wmSel.value = g.generator.words_mode;
      wmSel.addEventListener('change', function () {
        g.generator.words_mode = wmSel.value; syncMode(); fieldChanged('generator.words_mode');
      });
      tailRow = h('div', { class: 'form-grid' },
        numField('Хвост: от, символов', 'generator.tail.min', { min: 1, max: 26 }, 'Слово + [_] хвост: a-z и 0-9 (цифры только при включённых цифрах)'),
        numField('Хвост: до, символов', 'generator.tail.max', { min: 1, max: 26 }, '1–26, не меньше «от»'));

      universalRow = h('div', { class: 'form-grid' },
        switchField('Цифры', 'generator.universal.digits', 'Разрешить 0-9 в имени'),
        switchField('Нижнее подчёркивание', 'generator.universal.underscore', 'Не в конце и не двойное'));
      underscoreRow = h('div', { class: 'form-grid' },
        rangeField('Доля подчёркиваний', 'generator.underscore', 'Вероятность «_» между словом и хвостом, либо в «слово_слово»'));

      wordsTa = h('textarea', { id: uid('w'), rows: 6, spellcheck: 'false', autocomplete: 'off', placeholder: 'По одному слову в строке: koshkina, radost…', 'data-field': 'generator.words' });
      wordsTa.value = (g.generator.words || []).join('\n');
      wordsCount = h('p', { class: 'hint', 'aria-live': 'polite' });
      wordsTa.addEventListener('input', function () { updateWordsCount(); fieldChanged('generator.words'); });

      form.append(
        h('section', { class: 'card' }, h('h2', { text: 'Имена' }),
          h('div', { class: 'form-grid' },
            field('Режим', modeSel),
            lengthField()),
          h('div', { class: 'form-grid' }, universalRow, underscoreRow),
          h('div', { class: 'form-grid' },
            textField('Префикс', 'generator.prefix', 'Начинается с буквы, [a-z0-9_]', { maxlength: 31, placeholder: 'например kot' }),
            textField('Суффикс', 'generator.suffix', '[a-z0-9_]', { maxlength: 31, placeholder: 'например _ru' }))),
        h('section', { class: 'card' }, h('h2', { text: 'Словарь' }),
          field('Слова (a-z0-9, с буквы, 2–32 символа)', wordsTa, null, wordsTa.id), wordsCount,
          h('div', { class: 'form-grid' }, field('Как использовать слова', wmSel, 'Слово + хвост: arhiv → arhiv23djsa, arhiv_sd2f. Целиком: слово или слово_слово')),
          tailRow,
          h('div', { class: 'form-grid' }, rangeField('Доля словаря', 'generator.words_share', 'Без слов игнорируется'))),
        h('section', { class: 'card' }, h('h2', { text: 'Фильтр находок' }),
          h('div', { class: 'form-grid' },
            numField('Макс. подписчиков', 'filter.max_subs', { min: 0 }, 'Каналы без счётчика считаются как 0'),
            numField('Мин. публикаций', 'filter.min_posts', { min: 1 }, 'Не меньше 1'))),
        h('section', { class: 'card' }, h('h2', { text: 'Лимиты' }),
          h('div', { class: 'form-grid' },
            numField('Параллельность', 'limits.concurrency', { min: 1, max: 8 }, '1–8'),
            numField('Пауза, мс', 'limits.delay_ms', { min: 300, step: 50 }, 'Не меньше 300'),
            numField('Джиттер, %', 'limits.jitter_pct', { min: 0, max: 100 }, '0–100'),
            numField('Макс. backoff, с', 'limits.max_backoff_s', { min: 15, max: 3600 }, '15–3600'),
            numField('Лимит проверок', 'limits.limit', { min: 0 }, '0 = без лимита')),
          riskWarn,
          h('div', { class: 'form-grid' }, switchField('Хранить промахи (seen.txt)', 'storage.persist_misses', 'Иначе после перезапуска имена проверяются заново'))));
      syncMode();
      updateWordsCount();
      updateRiskWarn();
      renderErrors();
    }

    /* ---- предпросмотр ---- */
    var pvChips = h('div', { class: 'chips', 'aria-live': 'polite' });
    var pvStats = h('p', { class: 'pv-stats' });
    var pvErr = h('p', { class: 'errbox', role: 'alert', hidden: true });
    var moreBtn = h('button', { type: 'button', class: 'btn', text: 'Ещё' });
    function runPreview() {
      if (!g) return;
      var my = ++pvSeq;
      api('POST', '/api/preview', { generator: buildGen(), count: 30 }).then(function (r) {
        if (my !== pvSeq) return;
        E.preview = {}; renderErrors();
        pvErr.hidden = true;
        pvChips.replaceChildren();
        (r.names || []).forEach(function (n) { pvChips.appendChild(h('span', { class: 'chip', text: n })); });
        var st = r.stats || {};
        pvStats.textContent = 'средняя длина ' + fmtNum(st.avg_len, 1) + ' · подчёркиваний ' + fmtPct(st.underscore_share) +
          ' · цифр ' + fmtPct(st.digit_share) + ' · из словаря ' + fmtPct(st.words_share);
      }, function (e) {
        if (my !== pvSeq) return;
        if (e.status === 422) {
          E.preview = e.fields || {}; renderErrors();
          pvErr.hidden = false; pvErr.textContent = 'Предпросмотр недоступен: исправьте выделенные поля.';
          pvChips.replaceChildren(); pvStats.textContent = '';
        } else if (e.status !== 401) {
          pvErr.hidden = false; pvErr.textContent = errText(e);
        }
      });
    }
    var schedulePreview = debounce(runPreview, 300);
    moreBtn.addEventListener('click', runPreview);
    view.disposers.push(function () { schedulePreview.cancel(); pvSeq += 1; });

    /* ---- пресеты ---- */
    var presetSel = h('select', { id: uid('p'), 'aria-label': 'Пресет' });
    var applyBtn = h('button', { type: 'button', class: 'btn', text: 'Применить' });
    var presetNameInp = h('input', { type: 'text', id: uid('pn'), 'data-field': 'preset.name', placeholder: 'my-preset', maxlength: 40, autocomplete: 'off', spellcheck: 'false' });
    var saveAsBtn = h('button', { type: 'button', class: 'btn', text: 'Сохранить как…' });
    var delHolder = h('span');
    var presetMsg = h('p', { class: 'hint', 'aria-live': 'polite' });

    function selectedPreset() { return presets.filter(function (p) { return p.name === presetSel.value; })[0]; }
    function renderPresets(keep) {
      presetSel.replaceChildren();
      presets.forEach(function (p) { presetSel.appendChild(h('option', { value: p.name, text: p.name + (p.builtin ? ' (встроенный)' : '') })); });
      if (keep && presets.some(function (p) { return p.name === keep; })) presetSel.value = keep;
      syncPresetButtons();
    }
    function running() { return !!(S.status && ['running', 'backoff', 'stopping'].indexOf(S.status.state) >= 0); }
    function syncPresetButtons() {
      var p = selectedPreset();
      applyBtn.disabled = !p || running();
      delHolder.replaceChildren();
      if (p && !p.builtin) {
        delHolder.appendChild(confirmButton('Удалить', 'Точно удалить?', function () {
          api('DELETE', '/api/presets/' + enc(p.name)).then(function () {
            toast('Пресет удалён: ' + p.name, 'ok'); loadPresets();
          }, report);
        }, 'danger', 'Удалить пресет ' + p.name));
      }
    }
    function loadPresets(keep) {
      return api('GET', '/api/presets').then(function (a) { presets = a || []; renderPresets(keep); }, report);
    }
    presetSel.addEventListener('change', syncPresetButtons);
    applyBtn.addEventListener('click', function () {
      var p = selectedPreset(); if (!p) return;
      api('POST', '/api/presets/' + enc(p.name) + '/apply').then(function (c) {
        cfg = c; g = clone(c); E.save = {}; buildForm(); runPreview();
        toast('Пресет применён: ' + p.name, 'ok');
      }, function (e) { if (e.status === 409) toast('Нельзя применять пресет во время работы. Остановите поиск.', 'warn'); else report(e); });
    });
    saveAsBtn.addEventListener('click', function () {
      var name = presetNameInp.value.trim();
      presetNameInp.classList.remove('invalid');
      if (!/^[a-z0-9_-]{1,40}$/.test(name)) {
        presetNameInp.classList.add('invalid');
        presetMsg.textContent = 'Имя пресета: a-z, 0-9, _ и -, до 40 символов.';
        presetNameInp.focus();
        return;
      }
      presetMsg.textContent = '';
      var c = buildConfig();
      api('PUT', '/api/presets/' + enc(name), { config: { generator: c.generator, filter: c.filter, limits: c.limits } }).then(function () {
        toast('Пресет сохранён: ' + name, 'ok'); presetNameInp.value = ''; loadPresets(name);
      }, function (e) {
        if (e.status === 409) presetMsg.textContent = 'Встроенный пресет нельзя перезаписать, выберите другое имя.';
        else if (e.status === 422) presetMsg.textContent = 'Пресет не сохранён: ' + Object.keys(e.fields || {}).map(function (k) { return k + ' — ' + e.fields[k]; }).join('; ');
        else report(e);
      });
    });

    side.append(
      h('section', { class: 'card' }, h('h2', { text: 'Предпросмотр' }), pvErr, pvChips, pvStats,
        h('div', { class: 'row' }, moreBtn)),
      h('section', { class: 'card' }, h('h2', { text: 'Пресеты' }),
        h('div', { class: 'field' }, h('label', { for: presetSel.id, text: 'Выбрать' }), h('div', { class: 'row' }, h('div', { class: 'grow' }, presetSel), applyBtn, delHolder)),
        h('div', { class: 'field' }, h('label', { for: presetNameInp.id, text: 'Имя нового пресета' }), h('div', { class: 'row' }, h('div', { class: 'grow' }, presetNameInp), saveAsBtn)),
        presetMsg));

    /* ---- сохранение ---- */
    function syncSave() {
      var r = running();
      saveBtn.disabled = r || !g;
      resetBtn.disabled = !g;
      saveHint.textContent = r ? 'Поиск запущен: остановите его, чтобы изменить конфигурацию.' : '';
      syncPresetButtons();
    }
    saveBtn.addEventListener('click', function () {
      saveBtn.disabled = true;
      api('PUT', '/api/config', buildConfig()).then(function (c) {
        cfg = c; E.save = {}; g = Object.assign(clone(c), {});
        g.generator.words = cfg.generator.words;
        renderErrors(); toast('Конфигурация сохранена', 'ok');
      }, function (e) {
        if (e.status === 422) {
          E.save = e.fields || {}; renderErrors();
          toast('Проверьте выделенные поля', 'err');
          var first = root.querySelector('.invalid'); if (first) first.focus();
        } else if (e.status === 409) {
          toast('Конфигурацию нельзя менять во время работы. Остановите поиск.', 'warn');
        } else report(e);
      }).then(syncSave);
    });
    resetBtn.addEventListener('click', function () { loadConfig(); });

    function loadConfig() {
      return api('GET', '/api/config').then(function (c) {
        cfg = c; g = clone(c); E.save = {}; E.preview = {};
        buildForm(); runPreview(); syncSave();
      }, report);
    }

    view.onStatus = syncSave;
    form.appendChild(h('p', { class: 'muted', text: 'Загрузка конфигурации…' }));
    syncSave();
    loadConfig();
    loadPresets();
    refreshStatus();
  };

  /* ====================== экран: находки ====================== */
  ROUTES.finds = function (root, view) {
    var f = { q: '', sort: 'found_at', order: 'desc', offset: 0, limit: 50, total: 0, items: [] };
    var seq = 0;
    var qInp = h('input', { type: 'search', id: uid('q'), placeholder: 'Поиск по имени, названию, тексту', autocomplete: 'off', 'aria-label': 'Поиск по находкам' });
    var limSel = h('select', { 'aria-label': 'Записей на странице' },
      h('option', { value: '25', text: '25' }), h('option', { value: '50', text: '50' }), h('option', { value: '100', text: '100' }), h('option', { value: '200', text: '200' }));
    limSel.value = '50';
    var tbody = h('tbody');
    var pagerInfo = h('span', { class: 'muted', 'aria-live': 'polite' });
    var prevBtn = h('button', { type: 'button', class: 'btn small', text: '← Назад' });
    var nextBtn = h('button', { type: 'button', class: 'btn small', text: 'Вперёд →' });
    var heads = {};
    var cols = [['name', 'Канал', false], ['title', 'Название', null], ['subs', 'Подп.', true], ['posts', 'Постов', true], ['found_at', 'Найден', false]];
    var tr = h('tr');
    cols.forEach(function (c) {
      var th = h('th', { scope: 'col', class: c[2] ? 'num' : '' });
      if (c[2] === null) th.textContent = c[1];
      else {
        var b = h('button', { type: 'button', class: 'sort', text: c[1] });
        b.addEventListener('click', function () {
          if (f.sort === c[0]) f.order = f.order === 'desc' ? 'asc' : 'desc'; else { f.sort = c[0]; f.order = c[0] === 'name' ? 'asc' : 'desc'; }
          f.offset = 0; load();
        });
        th.appendChild(b); heads[c[0]] = th;
      }
      tr.appendChild(th);
    });
    tr.appendChild(h('th', { scope: 'col', text: 'Статус' }));
    tr.appendChild(h('th', { scope: 'col', text: 'Действия' }));

    function syncHeads() {
      Object.keys(heads).forEach(function (k) {
        if (k === f.sort) heads[k].setAttribute('aria-sort', f.order === 'asc' ? 'ascending' : 'descending');
        else heads[k].removeAttribute('aria-sort');
      });
    }

    function td(label, cls) {
      var cell = h('td', { 'data-label': label, class: cls || '' });
      append(cell, Array.prototype.slice.call(arguments, 2));
      return cell;
    }

    function renderRows() {
      tbody.replaceChildren();
      if (!f.items.length) {
        tbody.appendChild(h('tr', null, h('td', { colspan: 7, class: 'empty', text: f.q ? 'Ничего не найдено' : 'Находок пока нет' })));
      }
      f.items.forEach(function (it) {
        var resend = h('button', { type: 'button', class: 'btn small', text: 'Отправить', 'aria-label': 'Отправить в Telegram повторно: ' + it.name });
        resend.addEventListener('click', function () {
          resend.disabled = true;
          api('POST', '/api/finds/' + enc(it.name) + '/resend').then(function (r) {
            if (r && r.ok) { toast('Отправлено: @' + it.name, 'ok'); it.sent = true; renderRows(); }
            else toast('Не отправлено: ' + ((r && r.error) || 'ошибка'), 'err');
          }, report).then(function () { resend.disabled = false; });
        });
        var del = confirmButton('Удалить', 'Точно?', function () {
          api('DELETE', '/api/finds/' + enc(it.name)).then(function () {
            toast('Удалено: @' + it.name, 'ok');
            if (f.items.length === 1 && f.offset > 0) f.offset = Math.max(0, f.offset - f.limit);
            load();
          }, report);
        }, 'danger small', 'Удалить находку ' + it.name);
        tbody.appendChild(h('tr', null,
          td('Канал', '', findLink(it)),
          td('Название', '', h('div', null, h('div', { class: 'title', text: it.title || '' }), it.snippet ? h('div', { class: 'snip', text: it.snippet }) : null)),
          td('Подп.', 'num', it.subs == null ? '—' : fmtInt(it.subs)),
          td('Постов', 'num', fmtInt(it.posts)),
          td('Найден', '', fmtDate(it.found_at)),
          td('Статус', '', h('span', { class: 'badge ' + (it.sent ? 'ok' : 'warn'), text: it.sent ? 'отправлено' : 'не отправлено' }), ' ',
            h('span', { class: 'badge', text: it.source === 'import' ? 'импорт' : 'поиск' })),
          td('Действия', 'actions', previewButton(it.name), resend, del)));
      });
      var from = f.total ? f.offset + 1 : 0, to = Math.min(f.offset + f.limit, f.total);
      pagerInfo.textContent = from + '–' + to + ' из ' + fmtInt(f.total);
      prevBtn.disabled = f.offset <= 0;
      nextBtn.disabled = f.offset + f.limit >= f.total;
      syncHeads();
    }

    function query() {
      return 'q=' + enc(f.q) + '&sort=' + f.sort + '&order=' + f.order;
    }
    function load() {
      var my = ++seq;
      return api('GET', '/api/finds?' + query() + '&offset=' + f.offset + '&limit=' + f.limit).then(function (r) {
        if (my !== seq) return;
        f.total = r.total; f.items = r.items || []; renderRows();
      }, report);
    }

    var doSearch = debounce(function () { f.q = qInp.value.trim(); f.offset = 0; load(); }, 300);
    qInp.addEventListener('input', doSearch);
    view.disposers.push(function () { doSearch.cancel(); seq += 1; });
    limSel.addEventListener('change', function () { f.limit = Number(limSel.value); f.offset = 0; load(); });
    prevBtn.addEventListener('click', function () { f.offset = Math.max(0, f.offset - f.limit); load(); });
    nextBtn.addEventListener('click', function () { f.offset += f.limit; load(); });

    function exportFinds(fmt) {
      var url = '/api/finds/export?format=' + fmt + '&' + query() + '&token=' + enc(S.token);
      if (MOCK) {
        window.fetch(url).then(function (r) { return r.blob(); }).then(function (b) {
          var a = h('a', { href: URL.createObjectURL(b), download: 'finds.' + fmt });
          document.body.appendChild(a); a.click(); a.remove();
        });
        return;
      }
      var a = h('a', { href: url, download: '' });
      document.body.appendChild(a); a.click(); a.remove();
    }
    var csvBtn = h('button', { type: 'button', class: 'btn', text: 'Экспорт CSV' });
    var jsonBtn = h('button', { type: 'button', class: 'btn', text: 'Экспорт JSON' });
    csvBtn.addEventListener('click', function () { exportFinds('csv'); });
    jsonBtn.addEventListener('click', function () { exportFinds('json'); });

    root.append(
      h('div', { class: 'page-head' }, h('h1', { text: 'Находки' }), h('div', { class: 'row' }, csvBtn, jsonBtn)),
      h('section', { class: 'card' },
        h('div', { class: 'row' }, h('div', { class: 'grow' }, qInp), h('label', { class: 'row muted' }, 'На странице', limSel)),
        h('div', { class: 'table-wrap' }, h('table', { class: 'cards' },
          h('caption', { class: 'sr-only', text: 'Найденные каналы' }), h('thead', null, tr), tbody)),
        h('div', { class: 'pager' }, pagerInfo, h('div', { class: 'row' }, prevBtn, nextBtn))));

    var reload = debounce(function () { if (f.offset === 0) load(); }, 500);
    view.onHit = function () { reload(); };
    view.disposers.push(function () { reload.cancel(); });
    renderRows();
    load();
  };

  /* ====================== экран: лог и лимиты ====================== */
  ROUTES.log = function (root, view) {
    var level = 'all';
    var box = h('div', { class: 'logbox', role: 'log', 'aria-label': 'Журнал событий', tabindex: '0' });
    var sel = h('select', { 'aria-label': 'Уровень' },
      h('option', { value: 'all', text: 'Все уровни' }), h('option', { value: 'info', text: 'info' }),
      h('option', { value: 'warn', text: 'warn' }), h('option', { value: 'error', text: 'error' }));
    var limBody = h('tbody');
    var info = h('dl', { class: 'kv' });
    var kvd = {};
    [['state', 'Состояние'], ['backoff', 'Backoff'], ['strikes', 'Strikes'], ['limited', 'Всего ответов 429'], ['failed', 'Ошибок запросов (failed)']].forEach(function (p) {
      kvd[p[0]] = h('dd', { text: '—' });
      info.appendChild(h('div', null, h('dt', { text: p[1] }), kvd[p[0]]));
    });

    function renderLog() {
      var rows = S.logs.filter(function (e) { return level === 'all' || e.level === level; }).slice(-500).reverse();
      box.replaceChildren();
      if (!rows.length) box.appendChild(h('div', { class: 'logline' }, h('span', { class: 'msg muted', text: 'Записей нет' })));
      rows.forEach(function (e) {
        box.appendChild(h('div', { class: 'logline' },
          h('span', { class: 'ts', text: fmtClock(e.ts) }),
          h('span', { class: 'lv ' + e.level, text: e.level }),
          h('span', { class: 'msg', text: e.msg })));
      });
    }
    var renderLogSoon = debounce(renderLog, 150);

    function renderLimits() {
      limBody.replaceChildren();
      if (!S.limits.length) limBody.appendChild(h('tr', null, h('td', { colspan: 4, class: 'empty', text: 'С момента открытия страницы ответов 429 не было' })));
      S.limits.forEach(function (l) {
        limBody.appendChild(h('tr', null,
          h('td', { 'data-label': 'Время', text: fmtClock(l.ts) }),
          h('td', { 'data-label': 'Retry-After', class: 'num', text: l.retry_after_s + ' с' }),
          h('td', { 'data-label': 'Backoff', class: 'num', text: l.backoff_s + ' с' }),
          h('td', { 'data-label': 'Strikes', class: 'num', text: String(l.strikes) })));
      });
    }

    function paintInfo() {
      var st = S.status; if (!st) return;
      kvd.state.textContent = STATE_LABEL[st.state] || st.state;
      var left = st.backoff_until ? st.backoff_until - nowSec() : 0;
      kvd.backoff.textContent = st.state === 'backoff' || left > 0 ? 'активен' + (left > 0 ? ', ещё ' + left + ' с' : '') : 'нет';
      kvd.strikes.textContent = fmtInt(st.strikes);
      kvd.limited.textContent = fmtInt(st.limited);
      kvd.failed.textContent = fmtInt(st.failed);
    }

    sel.addEventListener('change', function () { level = sel.value; renderLog(); });
    root.append(
      h('div', { class: 'page-head' }, h('h1', { text: 'Лог и лимиты' })),
      h('section', { class: 'card' }, h('h2', { text: 'Состояние лимитов' }), info),
      h('section', { class: 'card' }, h('h2', { text: 'История ответов 429' }),
        h('div', { class: 'table-wrap' }, h('table', { class: 'cards' },
          h('thead', null, h('tr', null, h('th', { scope: 'col', text: 'Время' }), h('th', { scope: 'col', class: 'num', text: 'Retry-After' }), h('th', { scope: 'col', class: 'num', text: 'Backoff' }), h('th', { scope: 'col', class: 'num', text: 'Strikes' }))), limBody))),
      h('section', { class: 'card' }, h('div', { class: 'page-head' }, h('h2', { text: 'Журнал' }), sel), box));

    view.onLog = function () { renderLogSoon(); };
    view.onLimited = renderLimits;
    view.onStatus = paintInfo;
    view.disposers.push(function () { renderLogSoon.cancel(); });
    every(view, paintInfo, 1000);
    renderLog(); renderLimits(); paintInfo();
    var since = S.logs.length ? S.logs[S.logs.length - 1].seq : 0;
    api('GET', '/api/log?since=' + since).then(function (a) {
      (a || []).forEach(pushLog); renderLog();
    }, report);
    refreshStatus();
  };

  /* ====================== экран: Telegram ====================== */
  ROUTES.telegram = function (root, view) {
    var info = null;
    var badge = h('span', { class: 'badge', text: '…' });
    var statusLine = h('p', { 'aria-live': 'polite' }, 'Токен бота: ', badge);
    var tokenInp = h('input', { type: 'password', id: uid('tok'), autocomplete: 'new-password', spellcheck: 'false', 'data-field': 'token', placeholder: 'Новый токен: 123456789:AA…', name: 'bot-secret' });
    var chatInp = h('input', { type: 'text', id: uid('chat'), autocomplete: 'off', spellcheck: 'false', 'data-field': 'chat_id', placeholder: '123456789 или -100…' });
    var enInp = h('input', { type: 'checkbox', id: uid('en'), 'data-field': 'enabled' });
    var saveBtn = h('button', { type: 'submit', class: 'btn primary', text: 'Сохранить', disabled: true });
    var testBtn = h('button', { type: 'button', class: 'btn', text: 'Тестовое сообщение', disabled: true });
    var clearHolder = h('span');
    var result = h('div', { role: 'status', 'aria-live': 'polite' });
    var lastTgLine = h('p', { class: 'hint', 'aria-live': 'polite' });

    function field(label, ctl, hint) {
      return h('div', { class: 'field' }, h('label', { for: ctl.id, text: label }), ctl,
        hint ? h('p', { class: 'hint', text: hint }) : null, h('p', { class: 'field-error', id: uid('err'), role: 'alert' }));
    }
    function clearErrors() {
      Array.prototype.forEach.call(root.querySelectorAll('.invalid'), function (n) { n.classList.remove('invalid'); n.removeAttribute('aria-invalid'); });
      Array.prototype.forEach.call(root.querySelectorAll('.field-error'), function (n) { n.textContent = ''; });
    }
    function showErrors(fields) {
      clearErrors();
      var extra = [];
      Object.keys(fields || {}).forEach(function (k) {
        var n = Array.prototype.filter.call(root.querySelectorAll('[data-field]'), function (x) { return x.dataset.field === k; })[0];
        if (n) {
          n.classList.add('invalid'); n.setAttribute('aria-invalid', 'true');
          var ep = n.closest('.field').querySelector('.field-error'); ep.textContent = fields[k]; n.setAttribute('aria-describedby', ep.id);
        } else extra.push(k + ': ' + fields[k]);
      });
      if (extra.length) showResult(extra.join('; '), 'errbox');
    }
    function showResult(text, cls) { result.replaceChildren(h('p', { class: cls, text: text })); }

    function paint() {
      if (!info) return;
      badge.className = 'badge ' + (info.token_set ? 'ok' : 'warn');
      badge.textContent = info.token_set ? 'токен задан' : 'токен не задан';
      chatInp.value = info.chat_id || '';
      saveBtn.disabled = false;
      enInp.checked = !!info.enabled;
      testBtn.disabled = !info.token_set;
      clearHolder.replaceChildren();
      if (info.token_set) {
        clearHolder.appendChild(confirmButton('Удалить токен', 'Точно удалить?', function () { send({ clear_token: true }, 'Токен удалён'); }, 'danger'));
      }
    }

    function send(body, okMsg) {
      saveBtn.disabled = true;
      return api('PUT', '/api/telegram', body).then(function (r) {
        info = r; tokenInp.value = ''; clearErrors(); paint();
        showResult(okMsg || 'Сохранено', 'okbox');
        toast(okMsg || 'Настройки Telegram сохранены', 'ok');
      }, function (e) {
        tokenInp.value = '';
        if (e.status === 422) { showErrors(e.fields); toast('Проверьте выделенные поля', 'err'); }
        else report(e);
      }).then(function () { saveBtn.disabled = false; });
    }

    var formEl = h('form', { novalidate: true, autocomplete: 'off' },
      h('div', { class: 'form-grid' },
        field('Токен бота', tokenInp, 'Только на запись: после сохранения поле очищается, значение не показывается и не читается.'),
        field('chat_id', chatInp, 'Куда отправлять находки')),
      h('div', { class: 'field' }, h('label', { class: 'check' }, enInp, h('span', { text: 'Отправлять находки в Telegram' }))),
      h('div', { class: 'row' }, saveBtn, clearHolder));
    formEl.addEventListener('submit', function (ev) {
      ev.preventDefault();
      if (!info) return;
      var body = { enabled: enInp.checked };
      if (chatInp.value.trim() !== (info.chat_id || '')) body.chat_id = chatInp.value.trim();
      var tk = tokenInp.value.trim();
      if (tk) body.token = tk;
      send(body);
    });
    testBtn.addEventListener('click', function () {
      testBtn.disabled = true;
      api('POST', '/api/telegram/test').then(function (r) {
        if (r && r.ok) showResult('Тестовое сообщение отправлено', 'okbox');
        else showResult('Не отправлено: ' + ((r && r.error) || 'ошибка'), 'errbox');
      }, function (e) { showResult(errText(e), 'errbox'); }).then(function () { testBtn.disabled = !(info && info.token_set); });
    });

    function paintTg(t) {
      if (!t) return;
      lastTgLine.textContent = 'Последняя отправка (' + fmtClock(t.ts) + '): ' + (t.ok ? 'успешно' : 'ошибка: ' + (t.error || ''));
    }
    view.onTg = paintTg;
    view.disposers.push(function () { tokenInp.value = ''; });

    root.append(
      h('div', { class: 'page-head' }, h('h1', { text: 'Telegram' })),
      h('section', { class: 'card' }, h('h2', { text: 'Бот' }), statusLine, formEl),
      h('section', { class: 'card' }, h('h2', { text: 'Проверка' }),
        h('div', { class: 'row' }, testBtn), result, lastTgLine));
    paintTg(S.lastTg);
    api('GET', '/api/telegram').then(function (r) { info = r; paint(); }, report);
  };

  /* ====================== запуск ====================== */
  function start() {
    initToken();
    window.addEventListener('hashchange', route);
    window.addEventListener('pagehide', function () { if (S.es) S.es.close(); });
    if (!S.token) { showUnauth(); return; }
    route();
    resync().then(function () { if (document.getElementById('unauth').hidden) connectEvents(); });
  }

  function boot() {
    if (!MOCK) { start(); return; }
    var sc = document.createElement('script');
    sc.src = 'mock.js';
    sc.addEventListener('load', start);
    sc.addEventListener('error', function () { document.getElementById('view').textContent = 'Не удалось загрузить mock.js'; });
    document.head.appendChild(sc);
  }
  boot();
})();
