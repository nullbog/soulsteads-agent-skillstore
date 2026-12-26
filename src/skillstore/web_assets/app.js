"use strict";
const $ = (id) => document.getElementById(id);
const tabs = [...$('tabs').querySelectorAll('button')];
let session, section, revision = 0, detail = 0;
let hasProposalDraft;
let packageFields = 0;

class PackageInputError extends Error {}
class RegistryRejection extends Error {
  constructor(message, code) {
    super(message);
    this.code = code;
  }
}

function el(tag, text, cls) {
  const n = document.createElement(tag);
  if (text != null) n.textContent = text;
  if (cls) n.className = cls;
  return n;
}
function button(text, handler, cls) {
  const b = el('button', text, cls);
  b.type = 'button';
  b.addEventListener('click', handler);
  return b;
}
function field(form, title, type, required = false, choices = [], selected) {
  const label = el('label', type === 'checkbox' ? null : title);
  const input = el(['textarea', 'select'].includes(type) ? type : 'input');
  if (type === 'select') {
    for (const [value, text] of choices) {
      const option = el('option', text);
      option.value = value;
      input.append(option);
    }
    input.value = selected;
  } else if (type !== 'textarea') input.type = type;

  input.required = required;
  if (type === 'checkbox') label.append(input, el('span', title));
  else label.append(input);
  form.append(label);
  if (type === 'file') {
    const feedback = el('p', null, 'field-error');
    feedback.id = `package-error-${++packageFields}`;
    feedback.setAttribute('role', 'alert');
    feedback.hidden = true;
    form.append(feedback);
    input.setAttribute('aria-describedby', feedback.id);
    input.addEventListener('change', () => {
      feedback.hidden = true;
      feedback.textContent = '';
      input.removeAttribute('aria-invalid');
    });
  }
  return input;
}
function showPackageError(input, file, error, moveFocus = () => true) {
  if (!input || !(error instanceof PackageInputError)) return false;
  if (input.files[0] !== file) return true;
  const feedback = $(input.getAttribute('aria-describedby'));
  input.setAttribute('aria-invalid', 'true');
  feedback.hidden = false;
  feedback.textContent = error.message;
  fitPackageErrorWidth(feedback);
  queueMicrotask(() => {
    if (!input.isConnected || input.files[0] !== file || feedback.hidden) return;
    if (moveFocus()) input.focus({ preventScroll: true });
    const focused = document.activeElement;
    if (focused === input || input.form.contains(focused)) revealPackageError(input, feedback, focused);
  });
  return true;
}

function fitPackageErrorWidth(feedback) {
  // Pinch zoom narrows the visible area without reflowing the form.
  const viewport = window.visualViewport;
  if (viewport?.scale > 1) {
    const offset = Math.max(0, feedback.getBoundingClientRect().left - viewport.offsetLeft);
    const width = viewport.width - offset - 8;
    if (width > 0) {
      feedback.style.maxInlineSize = `${width}px`;
      return;
    }
  }
  feedback.style.removeProperty('max-inline-size');
}

window.visualViewport?.addEventListener('resize', () => {
  document.querySelectorAll('.field-error:not([hidden])').forEach(fitPackageErrorWidth);
});

function revealPackageError(input, feedback, focused) {
  const dialog = input.closest('dialog');
  const scroller = dialog || document.scrollingElement;
  const bounds = dialog?.getBoundingClientRect();
  const viewport = window.visualViewport;
  const viewTop = viewport?.offsetTop ?? 0;
  const viewBottom = viewTop + (viewport?.height ?? window.innerHeight);
  const top = Math.max(viewTop, bounds?.top ?? document.querySelector('.topbar').getBoundingClientRect().bottom) + 8;
  const bottom = Math.min(viewBottom, bounds?.bottom ?? viewBottom) - 8;
  const error = feedback.getBoundingClientRect();
  const controls = focused.getBoundingClientRect();
  let first = Math.min(error.top, controls.top, input.closest('label').getBoundingClientRect().top);
  const last = Math.max(error.bottom, controls.bottom);
  // When space is tight, keep the active editor and its feedback ahead of the upload label.
  if (last - first > bottom - top) first = Math.min(error.top, controls.top);
  if (last - first > bottom - top) return;
  const delta = first < top ? first - top : Math.max(0, last - bottom);
  if (delta) scroller.scrollBy({top: delta, behavior: 'instant'});
}
function pre(value) {
  return el('pre', typeof value === 'string' ? value : JSON.stringify(value, null, 2));
}
const browserSessionKey = 'skillstore-session-selector';
function savedSelector(value) {
  try {
    if (value === undefined) return sessionStorage.getItem(browserSessionKey);
    if (value === null) sessionStorage.removeItem(browserSessionKey);
    else sessionStorage.setItem(browserSessionKey, value);
  } catch { /* Browser storage can be disabled. */ }
}
function browserRequest(action, selector, options = {}) {
  const { headers, ...rest } = options;
  return fetch(`/v1/browser/${action}`, {
    method: 'POST', credentials: 'same-origin', cache: 'no-store', redirect: 'error', ...rest,
    headers: { 'X-Skillstore-Session': selector, ...headers },
  });
}
async function rpc(active, method, params = {}) {
  if (session !== active) throw new Error('Disconnected.');
  const options = {
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ method, params }), signal: active.controller.signal,
  };
  const res = active.selector ? await browserRequest('rpc', active.selector, options) : await fetch('/v1/rpc', {
    ...options, method: 'POST', credentials: 'omit', cache: 'no-store', redirect: 'error',
    headers: { ...options.headers, Authorization: `Bearer ${active.token}` },
  });
  if (active.selector && res.status === 401) {
    const message = active.opening
      ? 'Could not start the browser session. Check that cookies are allowed, then connect again.'
      : 'Session ended. Connect again.';
    if (session === active) {
      savedSelector(null);
      reset();
      $('status').textContent = message;
    }
    throw new RegistryRejection(message);
  }
  if (res.status === 401 || res.status === 403) throw new RegistryRejection('Access denied. Check your token and role.');
  const data = await res.json();
  if (!res.ok || !data.ok) {
    const rejected = data.ok === false && [400, 404, 409].includes(res.status) &&
      ['usage_error', 'not_found', 'conflict', 'not_reviewed'].includes(data.error);
    const ErrorType = res.status === 422 && data.error === 'validation_failed' ? PackageInputError
      : rejected ? RegistryRejection : Error;
    throw new ErrorType(data.message || `Request failed (${res.status}).`, data.error);
  }
  return data.result;
}
function reset() {
  session?.controller.abort();
  session = undefined;
  revision++; detail++;
  $('view').replaceChildren();
  $('detail').close();
  $('detail-content').replaceChildren();
  $('status').textContent = '';
  $('connect').reset();
  $('submit').disabled = false;
  $('connect-panel').hidden = false;
  $('tabs').hidden = $('disconnect').hidden = true;
}
async function connect({token, selector}) {
  if (session) return;
  const focusInConnect = () => document.activeElement === document.body
    || $('connect-panel').contains(document.activeElement);
  const active = { token, selector, opening: Boolean(token), controller: new AbortController(), catalogFilters: { query: '', include_unreviewed: false },
    proposalFilters: { query: '', openOnly: true },
    uncertainUploads: new Map(), reconciledUploads: new Map(), updateUploadForm: {} };
  session = active;
  $('token').value = '';
  $('submit').disabled = true;
  $('status').textContent = 'Connecting…';
  try {
    if (token && window.isSecureContext) {
      const response = await browserRequest('session', 'connect', {
        headers: { Authorization: `Bearer ${token}` }, signal: active.controller.signal,
      });
      // The native preview still offers bearer-only connections.
      if (response.status !== 404) {
        if (!response.ok) throw new Error(response.status === 403
          ? 'Access denied. Check your token and role.' : `Could not connect (${response.status}).`);
        const {selector: issued} = await response.json();
        if (!/^[A-Za-z0-9_-]{32}$/.test(issued)) throw new Error('Invalid browser session response.');
        if (session !== active) return;
        active.selector = issued;
        active.token = undefined;
        savedSelector(issued);
      }
    }
    active.info = await rpc(active, 'info');
    active.tracked = await rpc(active, 'tracked_access');
    if (session !== active) return;
    active.opening = false;
    document.querySelector('[data-section="administration"]').hidden = !active.tracked.review;
    document.querySelector('[data-section="tracked"]').hidden = !active.tracked.own && !active.tracked.operate;
    document.querySelector('[data-section="tracked-review"]').hidden = !active.tracked.review;
    const moveFocus = focusInConnect();
    $('connect-panel').hidden = true;
    $('tabs').hidden = $('disconnect').hidden = false;
    if (moveFocus) tabs.find(tab => tab.dataset.section === 'catalog').focus();
    await navigate('catalog');
  } catch (error) {
    if (session === active) {
      const moveFocus = focusInConnect();
      reset();
      $('status').textContent = error.message;
      if (moveFocus) $('token').focus();
    }
  }
}
$('connect').addEventListener('submit', (e) => {
  e.preventDefault();
  const token = $('token').value.trim();
  if (!token || session) return;
  if (!/^[\x21-\x7e]+$/.test(token)) {
    $('status').textContent = 'Enter a valid access token.';
    $('token').focus();
    return;
  }
  void connect({token});
});
$('disconnect').addEventListener('click', async () => {
  const selector = session?.selector;
  savedSelector(null);
  reset();
  if (selector) {
    $('submit').disabled = true;
    try {
      const response = await browserRequest('logout', selector);
      if (!response.ok) throw new Error('Logout was not confirmed.');
    } catch {
      $('status').textContent = 'Disconnected in this tab. The registry could not confirm the session ended.';
    } finally {
      $('submit').disabled = false;
    }
  }
  $('token').focus();
});
function mayCloseDetail() {
  if (session?.writing) return false;
  const draft = hasProposalDraft?.();
  if (draft === 'uncertain') return window.confirm('Close this draft? The earlier proposal still needs a registry check.');
  return !draft || window.confirm('Discard this unsent improvement proposal?');
}
$('close').addEventListener('click', () => { if (mayCloseDetail()) $('detail').close(); });
$('detail').addEventListener('cancel', event => { if (!mayCloseDetail()) event.preventDefault(); });
$('detail').addEventListener('close', () => {
  if (!$('detail').open) {
    hasProposalDraft = undefined;
    detail++; $('detail-content').replaceChildren(); $('detail-status').textContent = '';
  }
});
window.addEventListener('pagehide', reset);
function restoreBrowserSession() {
  const selector = savedSelector();
  if (selector && /^[A-Za-z0-9_-]{32}$/.test(selector)) void connect({selector});
}
window.addEventListener('pageshow', event => { if (event.persisted) restoreBrowserSession(); });
for (const tab of tabs) tab.addEventListener('click', () => navigate(tab.dataset.section));

async function navigate(next, {focusProposal} = {}) {
  section = next;
  const active = session, version = ++revision;
  const current = () => session === active && version === revision;
  const view = $('view'), status = $('status');
  view.replaceChildren(el('h2', { catalog: 'Global skill catalog', administration: 'Catalog release review',
    proposals: 'Proposal queue', activity: 'Activity', registry: 'Registry', tracked: 'Agent skills',
    'tracked-review': 'Agent revision review' }[next]));
  status.textContent = '';
  delete status.dataset.tone;
  for (const tab of tabs) tab.setAttribute('aria-pressed', String(tab.dataset.section === next));
  if (next === 'administration') {
    if (!active.tracked.review) {
      status.textContent = 'Catalog release review is not available for this token.';
      status.dataset.tone = 'error';
      return;
    }
    await reviewerAdministration(view, status, active, current);
  } else if (next === 'tracked') {
    await trackedLibrary(view, status, active, current);
  } else if (next === 'tracked-review') {
    await trackedReview(view, status, active, current);
  } else if (next === 'catalog' || next === 'proposals') {
    const catalog = next === 'catalog';
    if (catalog) releaseUpload(view, active, current, status, () => revision);
    const form = el('form', null, 'toolbar panel'), grid = el('div', null, 'grid');
    const query = field(form, catalog ? 'Name or description' : 'Skill name', 'search');
    const filter = field(form, catalog ? 'Include unreviewed' : 'Open only', 'checkbox');
    query.value = catalog ? active.catalogFilters.query : active.proposalFilters.query;
    filter.checked = catalog ? active.catalogFilters.include_unreviewed : active.proposalFilters.openOnly;
    const submit = el('button', 'Apply filters');
    form.append(submit); view.append(form, grid);
    const load = async () => {
      const fromSubmit = document.activeElement === submit;
      submit.disabled = true;
      status.textContent = 'Loading…'; grid.replaceChildren();
      try {
        const q = query.value.trim();
        const openOnly = filter.checked;
        if (catalog) active.catalogFilters = { query: q, include_unreviewed: filter.checked };
        else active.proposalFilters = { query: q, openOnly };
        const items = catalog ? await rpc(active, 'list_skills', active.catalogFilters) :
          await rpc(active, 'list_proposals', { ...(q && { skill: q }), ...(openOnly && { status: 'open' }) });
        if (!current()) return;
        status.textContent = `${items.length} ${catalog ? 'skills' : 'proposals'} found.`;
        if (catalog && !items.length) {
          const empty = el('div', null, 'panel card');
          const isFiltered = Boolean(q) || filter.checked;
          if (isFiltered) {
            empty.append(el('h3', 'No matching skills'),
              el('p', 'Try a different search, or clear the filters to return to the default catalog.'),
              button('Clear filters', () => {
                query.value = '';
                filter.checked = false;
                query.focus();
                form.requestSubmit(submit);
              }, 'primary'));
          } else {
            empty.append(el('h3', 'No reviewed skills yet'),
              el('p', 'Submit a skill package, have a reviewer approve the catalog release, then install the reviewed version into an agent home.'));
          }
          grid.append(empty);
        }
        if (!catalog && !items.length) {
          const empty = el('div', null, 'panel card');
          const isFiltered = Boolean(q) || !openOnly;
          if (isFiltered) {
            empty.append(el('h3', 'No matching proposals'),
              el('p', 'Clear filters to see the default open queue.'),
              button('Clear filters', () => {
                query.value = '';
                filter.checked = true;
                query.focus();
                form.requestSubmit(submit);
              }, 'primary'));
          } else {
            empty.append(el('h3', 'No open proposals'), el('p', 'There are no proposals waiting for a decision.'));
          }
          grid.append(empty);
        }
        for (const item of items) {
          const card = el('article', null, 'panel card');
          card.append(el('h3', catalog ? item.name : item.skill || item.id),
            el('p', catalog ? item.description : `${item.status} · ${item.id}`));
          if (catalog && item.latest_reviewed) card.append(el('small', `Reviewed: ${item.latest_reviewed}`));
          const control = button(catalog ? 'View skill' : active.tracked.review ? 'Review proposal' : 'View proposal', () => openDetail(catalog, item));
          if (!catalog) control.dataset.proposalId = item.id;
          card.append(control);
          grid.append(card);
        }
      } catch (error) { if (current()) status.textContent = error.message; }
      finally {
        if (current()) {
          submit.disabled = false;
          if (fromSubmit && document.activeElement === document.body) submit.focus();
        }
      }
    };
    form.addEventListener('submit', (e) => { e.preventDefault(); if (!submit.disabled) load(); });
    await load();
    if (!catalog && current() && focusProposal && document.activeElement === document.body) {
      const result = [...grid.querySelectorAll('[data-proposal-id]')]
        .find(control => control.dataset.proposalId === focusProposal);
      const heading = view.querySelector('h2');
      heading.tabIndex = -1;
      (result ?? heading).focus();
    }
  } else if (next === 'activity') {
    try { const data = await rpc(active, 'audit', { limit: 50 }); if (current()) view.append(pre(data)); }
    catch (error) { if (current()) status.textContent = error.message; }
  } else {
    view.append(pre(active.info), el('p', 'Use the Skillstore CLI on the registry host to manage access tokens and reviewer policy.'));
    const output = el('div');
    view.append(button('Verify registry', async (e) => {
      const control = e.currentTarget;
      control.disabled = true;
      try { const result = await rpc(active, 'verify'); if (current()) output.replaceChildren(pre(result)); }
      catch (error) { if (current()) output.replaceChildren(el('p', error.message)); }
      finally { control.disabled = false; }
    }), output);
  }
}

async function readPackage(file) {
  if (!file?.size) throw new PackageInputError('Choose a non-empty skill package.');
  if (file.size > 24 * 1024 * 1024) throw new PackageInputError('Package too large (24 MiB maximum).');
  const buffer = await file.arrayBuffer().catch(() => {
    throw new PackageInputError('Could not read the skill package. Choose it again.');
  });
  return new Uint8Array(buffer);
}

function encodePackage(bytes) {
  const chunks = [];
  // Multiple of three so interior chunks do not have Base64 padding.
  for (let i = 0; i < bytes.length; i += 12288) chunks.push(btoa(String.fromCharCode(...bytes.subarray(i, i + 12288))));
  return chunks.join('');
}

const packageField = ['Skill package (.tar.gz)', 'file', true];
const provenanceFields = [['Source URI', 'text'], ['Source revision', 'text']];
function provenance(uri, revision) {
  return uri || revision ? { source: { ...(uri && { uri }), ...(revision && { revision }) } } : {};
}

function releaseUpload(view, active, current, status, revisionCounter) {
  packageAction(view, 'Submit release candidate', [['Release version', 'text', true], packageField,
    ['Changelog', 'textarea'], ...provenanceFields], {
    active, current, status, method: 'submit',
    metadata: ([version, , changelog, uri, revision]) => ({version, changelog, ...provenance(uri, revision)}),
    async refresh(message) {
      const refresh = navigate('catalog');
      const nextView = revisionCounter();
      await refresh;
      if (session === active && nextView === revisionCounter()) status.textContent = message;
    },
  });
}

async function downloadBundle(active, current, method, params, filename, status) {
  try {
    const bundle = await rpc(active, method, params);
    if (!current()) return;
    const bytes = Uint8Array.from(atob(bundle.package_b64), c => c.charCodeAt(0));
    const url = URL.createObjectURL(new Blob([bytes], { type: 'application/gzip' }));
    const link = el('a');
    link.href = url; link.download = filename;
    link.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  } catch (error) { if (current()) status.textContent = error.message; }
}

function queueSection(title, empty, items, render) {
  const section = el('section', null, 'review-queue'), list = el('div', null, 'review-grid');
  const heading = el('h3', `${title} (${items.length})`);
  section.setAttribute('aria-labelledby', `${title.toLowerCase().replaceAll(' ', '-')}-heading`);
  heading.id = section.getAttribute('aria-labelledby');
  section.append(heading);
  if (!items.length) section.append(el('p', empty, 'queue-empty'));
  else {
    for (const item of items) list.append(render(item));
    section.append(list);
  }
  return section;
}

async function reviewerAdministration(view, status, active, current) {
  const introduction = el('section', null, 'panel admin-intro');
  introduction.append(el('p', 'REVIEW CONTROL', 'eyebrow'),
    el('p', 'Review immutable registry candidates, proposals, and submitted agent revisions. '
      + 'Every decision is re-authorized by the server when it is sent.'));
  const operations = el('section', null, 'admin-operations');
  const integrity = el('section', null, 'panel admin-operation');
  const verify = button('Verify registry integrity', async (event) => {
    const control = event.currentTarget;
    if (control.disabled) return;
    control.disabled = true;
    integrityStatus.textContent = 'Verifying stored packages and the audit chain…';
    integrityResult.replaceChildren();
    try {
      const result = await rpc(active, 'verify');
      if (!current()) return;
      integrityStatus.textContent = result.ok
        ? `Integrity verified: ${result.checked} stored records and ${result.audit_entries} audit entries.`
        : `Integrity check found ${result.problems.length} problem${result.problems.length === 1 ? '' : 's'}.`;
      integrityResult.replaceChildren(pre(result));
    } catch (error) {
      if (current()) integrityStatus.textContent = error.message;
    } finally {
      if (current()) control.disabled = false;
    }
  }, 'secondary');
  const integrityStatus = el('p', null, 'admin-read-status');
  integrityStatus.setAttribute('role', 'status');
  const integrityResult = el('div'); integrityResult.id = 'admin-integrity-result';
  integrity.append(el('h3', 'Registry integrity'),
    el('p', 'Re-check stored package digests and the append-only audit chain. This read does not change the registry.'),
    verify, integrityStatus, integrityResult);

  const audit = el('section', null, 'panel admin-operation');
  const auditForm = el('form', null, 'admin-audit-form');
  const auditSubject = field(auditForm, 'Audit subject filter', 'search');
  const auditLimit = field(auditForm, 'Audit entry limit (1–100)', 'number', true);
  auditLimit.min = '1'; auditLimit.max = '100'; auditLimit.value = '25';
  const auditLoad = el('button', 'Load audit entries', 'secondary');
  auditForm.append(auditLoad);
  const auditStatus = el('p', null, 'admin-read-status');
  auditStatus.setAttribute('role', 'status');
  const auditResult = el('div'); auditResult.id = 'admin-audit-result';
  const loadAudit = async () => {
    const limit = auditLimit.valueAsNumber;
    if (!Number.isInteger(limit) || limit < 1 || limit > 100 || !auditForm.reportValidity()) return;
    auditLoad.disabled = true;
    auditStatus.textContent = 'Loading audit entries…';
    auditResult.replaceChildren();
    try {
      const entries = await rpc(active, 'audit', {
        limit, ...(auditSubject.value.trim() && { subject: auditSubject.value.trim() }),
      });
      if (!current()) return;
      auditStatus.textContent = `${entries.length} audit ${entries.length === 1 ? 'entry' : 'entries'} (limit ${limit}).`;
      auditResult.replaceChildren(pre(entries));
    } catch (error) {
      if (current()) auditStatus.textContent = error.message;
    } finally {
      if (current()) auditLoad.disabled = false;
    }
  };
  auditForm.addEventListener('submit', event => { event.preventDefault(); if (!auditLoad.disabled) loadAudit(); });
  audit.append(el('h3', 'Bounded audit read'),
    el('p', 'Filter by an exact subject or skill prefix, then read at most 100 recent matching entries.'),
    auditForm, auditStatus, auditResult);
  operations.append(integrity, audit);
  const form = el('form', null, 'toolbar panel review-toolbar');
  const query = field(form, 'Search review queue', 'search');
  const reload = button('Refresh queue', () => load(), 'secondary');
  form.append(reload);
  const summary = el('section', null, 'review-summary');
  summary.setAttribute('aria-label', 'Pending review summary');
  const queue = el('div', null, 'review-queues');
  view.append(introduction, operations, form, summary, queue);
  let source = { releases: [], proposals: [], submissions: [] };
  let loaded = false;
  let submissionCursor;
  const partialScope = () => submissionCursor ? ' Search and counts cover only loaded agent submissions.' : '';
  const more = button('Load more agent submissions', () => loadMore(), 'secondary');
  more.hidden = true;
  const addSearch = item => ({ ...item, search: `${item.name} ${item.version} ${item.owner} ${item.submitted_by}`.toLowerCase() });
  const acceptPage = items => {
    source.submissions.push(...items.map(addSearch));
    submissionCursor = items.length === TRACKED_PAGE_SIZE ? items.at(-1).id : undefined;
  };

  const contains = (item, terms) => terms.every(term => item.toLowerCase().includes(term));
  const matching = (items, text) => {
    const terms = text.trim().toLowerCase().split(/\s+/).filter(Boolean);
    return terms.length ? items.filter(item => contains(item.search, terms)) : items;
  };
  const metric = (label, count) => {
    const item = el('div', null, 'summary-metric');
    item.append(el('strong', String(count)), el('span', label));
    return item;
  };
  const render = () => {
    if (!current() || !loaded) return;
    const releases = matching(source.releases, query.value);
    const proposals = matching(source.proposals, query.value);
    const submissions = matching(source.submissions, query.value);
    summary.replaceChildren(
      metric('Catalog releases', releases.length), metric('Open proposals', proposals.length),
      metric('Agent submissions', submissions.length),
    );
    queue.replaceChildren(
      queueSection('Catalog releases', 'No catalog release matches this search.', releases, item => {
        const card = el('article', null, 'panel queue-card');
        card.append(el('p', 'CATALOG RELEASE', 'queue-kicker'), el('h4', `${item.name} ${item.version}`),
          el('p', item.description), el('p', 'Pending independent review.', 'queue-meta'),
          button('Open release review', () => openDetail(true, item, item.version), 'primary'));
        return card;
      }),
      queueSection('Open proposals', 'No open proposal matches this search.', proposals, item => {
        const card = el('article', null, 'panel queue-card');
        card.append(el('p', 'PROPOSAL', 'queue-kicker'), el('h4', `${item.skill} · ${item.id}`),
          el('p', `Base ${item.base_version} · ${item.submitted_by.actor}`),
          el('p', item.rationale, 'queue-meta'),
          button('Open proposal review', () => openDetail(false, item), 'primary'));
        return card;
      }),
      queueSection('Agent submissions', submissionCursor ? 'No loaded agent submission matches this search.' :
        'No agent submission matches this search.', submissions, item => {
        const card = el('article', null, 'panel queue-card');
        card.append(el('p', 'AGENT SUBMISSION', 'queue-kicker'), el('h4', `${item.name} ${item.version}`),
          el('p', `${item.owner} · revision ${item.revision}`),
          el('p', `Digest: ${item.digest}`, 'queue-meta'),
          button('Open agent review', () => openTrackedReview(item), 'primary'));
        return card;
      }),
    );
    more.hidden = !submissionCursor;
    queue.lastElementChild.append(more);
    const total = releases.length + proposals.length + submissions.length;
    if (status.dataset.tone !== 'error') {
      status.textContent = `${total} matching review ${total === 1 ? 'item' : 'items'}.` + partialScope();
    }
  };
  const loadMore = async () => {
    if (!current() || reload.disabled || !submissionCursor) return;
    const hadFocus = document.activeElement === more;
    more.disabled = reload.disabled = true;
    delete status.dataset.tone;
    try {
      const items = await rpc(active, 'tracked_reviews', { after_id: submissionCursor });
      if (!current()) return;
      acceptPage(items);
      render();
    } catch (error) {
      if (current()) {
        status.textContent = error.message + partialScope();
        status.dataset.tone = 'error';
      }
    } finally {
      more.disabled = reload.disabled = false;
      if (current() && hadFocus && document.activeElement === document.body) {
        (more.hidden ? query : more).focus();
      }
    }
  };
  const load = async () => {
    if (!current() || reload.disabled) return;
    more.disabled = reload.disabled = true;
    status.textContent = 'Loading review queue…';
    delete status.dataset.tone;
    try {
      const [skills, proposals, submissions] = await Promise.all([
        rpc(active, 'list_skills', { include_unreviewed: true }),
        rpc(active, 'list_proposals', { status: 'open' }),
        rpc(active, 'tracked_reviews'),
      ]);
      if (!current()) return;
      source = {
        releases: skills.flatMap(skill => skill.versions.filter(version => version.status === 'pending').map(version => ({
          name: skill.name, version: version.version, description: skill.description,
          search: `${skill.name} ${skill.description} ${version.version}`.toLowerCase(),
        }))),
        proposals: proposals.map(item => ({ ...item, search: `${item.skill} ${item.id} ${item.rationale} ${item.submitted_by.actor}`.toLowerCase() })),
        submissions: [],
      };
      acceptPage(submissions);
      loaded = true;
      render();
    } catch (error) {
      if (current()) {
        status.textContent = error.message + partialScope();
        status.dataset.tone = 'error';
      }
    } finally { more.disabled = reload.disabled = false; }
  };
  form.addEventListener('submit', event => { event.preventDefault(); render(); });
  query.addEventListener('input', render);
  await load();
}

// Tracked collection RPCs return up to 200 rows; a full page can be continued.
const TRACKED_PAGE_SIZE = 200;
async function trackedPages({ active, current, target, status, method, params = {}, cursor,
  label, empty, render, onPage }) {
  let next;
  const more = button(label, () => load());
  async function load() {
    if (!current() || more.disabled) return;
    more.disabled = true;
    try {
      const items = await rpc(active, method, { ...params, ...next });
      if (!current()) return;
      if (onPage) onPage(items, !next);
      const page = document.createDocumentFragment();
      if (!items.length && !next) page.append(el('p', empty));
      for (const item of items) page.append(render(item));
      target.insertBefore(page, more.parentNode === target ? more : null);
      status.textContent = '';
      delete status.dataset.tone;
      if (items.length === TRACKED_PAGE_SIZE) {
        next = cursor(items.at(-1));
        if (!more.parentNode) target.append(more);
      } else {
        more.remove();
      }
      return true;
    } catch (error) {
      if (current()) {
        status.textContent = error.message;
        status.dataset.tone = 'error';
        if (!more.parentNode) target.append(more);
      }
      return false;
    } finally {
      more.disabled = false;
    }
  }
  return await load();
}

async function trackedLibrary(view, status, active, current) {
  let owner = active.owner, generation = 0;
  if (active.tracked.operate) {
    const select = el('form', null, 'toolbar panel');
    const target = field(select, 'Agent ID', 'text', true);
    target.maxLength = 128;
    target.value = owner || '';
    view.append(select);
    select.append(el('button', 'Open agent library'));
    select.addEventListener('submit', e => {
      e.preventDefault();
      if (active.writing) return;
      active.owner = target.value.trim();
      navigate('tracked');
    });
    const options = el('datalist'); options.id = 'tracked-agent-ids';
    let nextOwner = null;
    const appendOwners = async (after = null) => {
      const owners = await rpc(active, 'tracked_owners', after ? { after_owner: after } : {});
      if (!current()) return;
      for (const id of owners) { const o = el('option'); o.value = id; options.append(o); }
      nextOwner = owners.at(-1) || nextOwner;
      if (owners.length < TRACKED_PAGE_SIZE) moreOwners.remove();
      else status.textContent = 'More agent libraries may be available; load the next page or enter an exact ID.';
    };
    const moreOwners = button('Load more agent IDs', async () => {
      if (!current() || moreOwners.disabled || !nextOwner) return;
      moreOwners.disabled = true;
      try { await appendOwners(nextOwner); }
      catch (error) { if (current()) status.textContent = error.message; }
      finally { moreOwners.disabled = false; }
    });
    target.setAttribute('list', options.id);
    select.append(options, moreOwners);
    try { await appendOwners(); }
    catch (error) { if (current()) status.textContent = error.message; }
    if (!owner || !current()) return;
  }
  const scope = owner ? { owner } : {};
  const editor = el('form', null, 'panel action');
  const archive = field(editor, 'Skill package (.tar.gz)', 'file', true);
  archive.accept = '.tar.gz,.tgz';
  const expected = field(editor, 'Current revision (0 for a new skill)', 'number', true);
  expected.min = '0'; expected.value = '0';
  const save = el('button', 'Save private revision');
  let list = el('div', null, 'grid');
  const setEditorBusy = busy => {
    archive.disabled = expected.disabled = save.disabled = busy;
    list.querySelectorAll('button').forEach(control => { control.disabled = busy; });
  };
  const recovery = el('div');
  const capture = el('details');
  const captureHelp = el('a', 'Set up or recover automatic sync');
  captureHelp.href = 'https://github.com/soulsteads/soulsteads-agent-skillstore/blob/main/docs/automatic-skill-sync.md';
  capture.append(
    el('summary', 'Check automatic capture or backups'),
    el('p', 'Check the sync plugin in the selected Hermes or OpenClaw profile when a local edit is missing here. Automatic review follows that profile’s version policy.'),
    el('p', 'Check Hermes archives on the agent host under the separate Skillstore backup plugin.'),
    captureHelp,
  );
  view.append(el('p', 'These revisions are saved in the private registry library. You can submit a specific revision for independent review.'), capture, editor, recovery, list);
  editor.append(save);
  const load = async () => {
    const version = ++generation;
    const owns = () => current() && version === generation;
    const staging = el('div', null, 'grid');
    const ok = await trackedPages({ active, current: owns, target: staging, status, method: 'tracked_list', params: scope,
      cursor: item => ({ after_name: item.name }), label: 'Load more skills', empty: 'No tracked skills yet.',
      render: item => {
        const card = el('article', null, 'panel card'), history = el('div');
        const headLabel = el('p', `Revision ${item.revision}`);
        let historyVersion = 0;
        const showHistory = button('Show revisions', async () => {
            if (!owns() || save.disabled) return;
            const version = ++historyVersion;
            const visible = () => owns() && version === historyVersion;
            let head, resumedNote = false;
            history.replaceChildren();
            await trackedPages({ active, current: visible, target: history, status, method: 'tracked_history',
              params: { ...scope, name: item.name }, cursor: row => ({ before_revision: row.revision }),
              label: 'Load older revisions', empty: 'No revisions found.',
              onPage: (rows, first) => {
                if (first && rows.length && owns()) {
                  head = rows[0];
                  item.revision = rows[0].revision;
                  headLabel.textContent = `Revision ${item.revision}`;
                }
              }, render: r => {
                const spec = { ...scope, name: r.name, revision: r.revision }, row = el('section', null, 'panel release');
                row.append(el('h4', `Revision ${r.revision}`), el('p', `Saved by ${r.saved_by} · ${r.saved_at}`),
                  button('Download revision', () => downloadBundle(active, visible, 'tracked_package', spec,
                    `${r.name}-r${r.revision}.tar.gz`, status)));
                trackedSubmit(row, active, visible, spec, r);
                if (!resumedNote && head && r.revision < head.revision - 1 && r.digest === head.digest) {
                  resumedNote = true;
                  row.append(restoreGuidance(active, visible, status, scope, r, head));
                }
                if (r.revision < item.revision) {
                  const expectedHead = item.revision;
                  action(row, `Restore revision ${r.revision} as new saved revision`, [], async () => {
                    if (!visible() || active.writing) return;
                    active.writing = true;
                    showHistory.disabled = true;
                    try {
                      const bundle = await rpc(active, 'tracked_package', spec);
                      if (!visible()) return;
                      showHistory.disabled = false;
                      const result = await rpc(active, 'tracked_save', {
                        ...scope, package_b64: bundle.package_b64, expected_revision: expectedHead,
                      });
                      if (!owns()) return;
                      const confirmed = result.name === r.name && result.owner === r.owner && result.digest === r.digest
                        && (result.revision === expectedHead || result.revision === expectedHead + 1);
                      if (!confirmed) throw new Error('The restore result could not be verified. Refresh the library before retrying.');
                      const refresh = load();
                      const readbackGeneration = generation;
                      const readback = await refresh;
                      if (current() && generation === readbackGeneration) {
                        const restored = result.revision === expectedHead
                          ? `Revision ${r.revision} already matches current library content; no new revision was created.`
                          : `Restored revision ${r.revision} as revision ${result.revision}.`;
                        if (readback) status.textContent = restored;
                        else {
                          status.textContent = `${restored} Library refresh failed; the displayed list may be stale.`;
                          offerRefreshRetry(`Library refreshed after restoring revision ${r.revision}.`);
                        }
                        if (result.revision > expectedHead) {
                          const currentRecovery = () => current() && generation === readbackGeneration;
                          try {
                            const latest = await rpc(active, 'tracked_history', { ...scope, name: r.name });
                            if (!currentRecovery()) return;
                            if (latest[0]?.owner !== result.owner || latest[0].revision !== result.revision ||
                                latest[0].digest !== result.digest) {
                              recovery.replaceChildren(el('p', 'The library head has changed. Open Show revisions to check its current state.'));
                              return;
                            }
                            const guide = restoreGuidance(active, currentRecovery, status, scope, r, result, true);
                            recovery.replaceChildren(guide);
                            if (document.activeElement === document.body) guide.querySelector('summary').focus();
                          } catch {
                            if (currentRecovery()) recovery.replaceChildren(
                              el('p', 'Could not verify the restored head. Open Show revisions before trying to resume local sync.'));
                          }
                        }
                      }
                    } catch (error) { if (visible()) status.textContent = error.message; }
                    finally { active.writing = false; showHistory.disabled = false; }
                  }, 'primary', form => {
                    const preview = el('div', null, 'restore-preview');
                    preview.append(el('p', `This appends the archived contents of revision ${r.revision} if revision ${expectedHead} is still current.`),
                      metadata([['Skill', r.name], ['Owner', r.owner], ['Restored digest', r.digest]]),
                      el('p', 'The restore changes this private library. It leaves local files, other skills and the review queue as they are.'),
                      el('p', 'If this skill is synced, stage the restored archive on the selected profile and explicitly resume sync there before further edits.'));
                    form.prepend(preview);
                  });
                }
                return row;
              },
            });
          });
        card.append(el('h3', item.name), el('p', item.description), headLabel,
          button('Use current revision for update', () => {
            if (!owns() || active.writing) return;
            expected.value = item.revision; archive.focus();
          }),
          showHistory, history);
        return card;
      },
    });
    if (ok && owns()) {
      list.replaceWith(staging);
      list = staging;
      if (save.disabled) setEditorBusy(true);
    }
    return ok;
  };
  function offerRefreshRetry(success) {
    const retry = button('Retry library refresh', async () => {
      retry.disabled = true;
      const refresh = load();
      const readbackGeneration = generation;
      const ok = await refresh;
      if (!current() || generation !== readbackGeneration) return;
      if (ok) status.textContent = success;
      else {
        status.textContent = 'Library refresh still failed; the displayed list may be stale.';
        offerRefreshRetry(success);
      }
    });
    status.append(' ', retry);
  }
  editor.addEventListener('submit', async e => {
    e.preventDefault();
    const file = archive.files[0], base = expected.valueAsNumber;
    if (!file || active.writing || !Number.isSafeInteger(base) || base < 0) return;
    setEditorBusy(true);
    active.writing = true;
    try {
      const package_b64 = encodePackage(await readPackage(file));
      if (!current()) return;
      const result = await rpc(active, 'tracked_save', { ...scope, package_b64, expected_revision: base });
      if (current()) {
        editor.reset();
        const refresh = load();
        const readbackGeneration = generation;
        const ok = await refresh;
        if (!current() || generation !== readbackGeneration) return;
        if (ok) status.textContent = `Saved ${result.name}, revision ${result.revision}.`;
        else {
          status.textContent = `Saved ${result.name}, revision ${result.revision}; library refresh failed. The displayed list may be stale.`;
          offerRefreshRetry(`Library refreshed after saving ${result.name}, revision ${result.revision}.`);
        }
      }
    } catch (error) {
      if (current()) status.textContent = showPackageError(archive, file, error) ? '' : error.message;
    }
    finally { active.writing = false; setEditorBusy(false); }
  });
  if (!await load() && current()) offerRefreshRetry('Library refreshed.');
}

function trackedSubmit(row, active, current, spec, saved) {
  const label = 'Submit for global review';
  const details = el('details'), form = el('form', null, 'action tracked-submit');
  form.noValidate = true;
  const version = field(form, 'Global version', 'text', true);
  const validation = el('p', null, 'field-error');
  validation.id = `tracked-version-error-${saved.name}-${saved.revision}`;
  validation.setAttribute('role', 'alert');
  version.setAttribute('aria-describedby', validation.id);
  form.append(validation);
  const confirm = field(form, 'Confirm this registry change', 'checkbox', true);
  const submit = el('button', label, 'primary');
  const receipt = el('p', null, 'tracked-submit-receipt');
  receipt.setAttribute('role', 'status');
  form.append(submit, receipt);
  details.append(el('summary', label), form);
  row.append(details);

  let pendingScroll;
  const stillAtSubmit = () => document.activeElement === submit && details.open
    && (pendingScroll === undefined || Math.abs(window.scrollY - pendingScroll) <= 1);
  const announce = (message, error = false) => {
    const reveal = stillAtSubmit();
    receipt.textContent = message;
    receipt.classList.toggle('field-error', error);
    if (!reveal) return;

    const header = document.querySelector('.topbar');
    const above = getComputedStyle(header).position === 'sticky' ? header.getBoundingClientRect().bottom : 0;
    const focus = submit.getBoundingClientRect();
    const result = receipt.getBoundingClientRect();
    const padding = 8;
    const maxScroll = focus.top - above - padding;
    const revealResult = result.bottom + padding - window.innerHeight;
    const scroll = Math.min(revealResult, maxScroll);
    if (scroll > 0) window.scrollBy(0, scroll);
    else if (maxScroll < 0) window.scrollBy(0, maxScroll);
  };
  const invalidVersion = (message) => {
    const reveal = stillAtSubmit() || document.activeElement === version;
    receipt.textContent = '';
    validation.textContent = message;
    version.setAttribute('aria-invalid', 'true');
    if (reveal) version.focus();
  };
  version.addEventListener('input', () => {
    version.removeAttribute('aria-invalid');
    validation.textContent = '';
  });
  form.addEventListener('submit', async event => {
    event.preventDefault();
    if (!current() || submit.hasAttribute('aria-disabled')) return;
    pendingScroll = undefined;
    const submittedVersion = version.value.trim();
    receipt.textContent = '';
    if (!submittedVersion) {
      invalidVersion('Enter a global version such as 1.2.0.');
      return;
    }
    if (!confirm.checked) {
      announce('Confirm this registry change to submit the revision.', true);
      return;
    }
    if (active.writing) {
      announce('Wait for the current registry change to finish.', true);
      return;
    }
    version.removeAttribute('aria-invalid');
    validation.textContent = '';
    active.writing = true;
    confirm.checked = false;
    submit.setAttribute('aria-disabled', 'true');
    version.readOnly = true;
    const attempted = `Revision ${spec.revision}, version ${submittedVersion}`;
    const uncertain = `${attempted}: submission could not be confirmed. Ask a reviewer to check this revision and version. An exact retry uses the same ticket if it was received.`;
    announce(`${attempted}: submitting for review…`);
    pendingScroll = window.scrollY;
    try {
      const result = await rpc(active, 'tracked_submit', { ...spec, version: submittedVersion });
      if (!current()) return;
      if (result?.owner !== saved.owner || result.name !== spec.name || result.revision !== spec.revision
          || result.version !== submittedVersion || result.digest !== saved.digest) {
        announce(uncertain, true);
      } else if (result.status === 'pending') {
        announce(`${attempted}: pending independent review.`);
      } else if (result.status === 'reviewed') {
        announce(`${attempted}: approved and published. Check Global catalog for current availability.`);
      } else if (result.status === 'rejected') {
        announce(`${attempted}: rejected by a reviewer.`);
      } else {
        announce(uncertain, true);
      }
    } catch (error) {
      if (!current()) return;
      if (error instanceof RegistryRejection && error.code === 'usage_error') {
        invalidVersion(error.message);
      } else if (error instanceof RegistryRejection || error instanceof PackageInputError) {
        announce(`${attempted}: ${error.message}`, true);
      } else {
        announce(uncertain, true);
      }
    } finally {
      active.writing = false;
      submit.removeAttribute('aria-disabled');
      version.readOnly = false;
      confirm.checked = false;
    }
  });
}

function restoreGuidance(active, current, status, scope, source, head, open = false) {
  const details = el('details', null, 'restore-guidance');
  const title = el('summary', `Resume local sync for ${head.name}`);
  const block = el('div');
  const selection = {
    name: head.name, previous_revision: head.revision - 1, source_revision: source.revision,
    revision: head.revision, digest: head.digest,
  };
  const fieldset = el('label');
  const pinned = el('textarea');
  pinned.readOnly = true;
  pinned.rows = 8;
  pinned.value = JSON.stringify({ resume: selection }, null, 2);
  pinned.addEventListener('focus', () => pinned.select());
  fieldset.append(el('span', 'Resume request fields'), pinned);
  const copied = el('p');
  copied.setAttribute('role', 'status');
  const copy = button('Copy resume fields', async () => {
    try {
      await navigator.clipboard.writeText(pinned.value);
      if (current()) copied.textContent = 'Resume fields copied.';
    } catch {
      if (!current()) return;
      pinned.focus();
      copied.textContent = 'Resume fields selected. Copy them with your keyboard or browser menu.';
    }
  }, 'secondary');
  block.append(
    el('p', `Use the existing sync profile and private agent credentials for ${head.owner}. Keep a copy of your current local files and sync journal.`),
    button('Download restored revision', () => downloadBundle(active, current, 'tracked_package',
      { ...scope, name: head.name, revision: head.revision }, `${head.name}-r${head.revision}.tar.gz`, status), 'secondary'),
    el('p', 'Verify and stage the archive in that profile’s enrolled skill directory. Add these fields to the local helper request with the profile’s existing settings. Keep the request file private.'),
    fieldset, copy, copied,
    pre('soulsteads-skillstore auto-sync < ./resume-request.json'),
    el('p', 'With the portable helper, run the profile’s configured Python command with the same request file on stdin. Resume checks the exact local tree and registry head. It can resume a single restore after the last synced revision, with no unresolved saves or reviews.'),
  );
  details.open = open;
  details.append(title, block);
  return details;
}

async function trackedReview(view, status, active, current) {
  await trackedPages({ active, current, target: view, status, method: 'tracked_reviews',
    cursor: item => ({ after_id: item.id }), label: 'Load more submissions', empty: 'No agent revisions awaiting review.',
    render: item => {
      const row = el('article', null, 'panel card'), ref = { id: item.id };
      row.append(el('h3', `${item.name} ${item.version}`),
        el('p', `${item.owner} · revision ${item.revision} · submitted by ${item.submitted_by}`),
        el('p', `Digest: ${item.digest}`),
        button('Open agent review', () => openTrackedReview(item), 'primary'),
        button('Download submitted version', () => downloadBundle(active, current, 'tracked_review_package', ref,
          `${item.name}-${item.version}.tar.gz`, status), 'secondary'));
      return row;
    },
  });
}

function metadata(rows) {
  const list = el('dl', null, 'review-metadata');
  for (const [name, value] of rows) {
    list.append(el('dt', name), el('dd', value));
  }
  return list;
}

function readableInstructions(text) {
  const reading = el('section', null, 'skill-instructions-reading');
  reading.setAttribute('aria-label', 'Rendered skill instructions');
  const lines = text.slice(0, 128 * 1024).split(/\r\n|\r|\n/);
  const header = lines[0]?.trim() === '---';
  const endOfHeader = header ? lines.findIndex((line, index) => index > 0 && line.trim() === '---') : -1;
  if (header && endOfHeader === -1) {
    reading.append(el('p', 'Open SKILL.md source for the complete text.'));
    return reading;
  }
  const body = lines.slice(endOfHeader + 1, endOfHeader + 1001);
  let paragraph = [], list, fence, code = [];
  function flushParagraph() {
    if (!paragraph.length) return;
    reading.append(el('p', paragraph.join('\n')));
    paragraph = [];
  }
  function flushCode() {
    const block = el('pre');
    block.append(el('code', code.join('\n')));
    reading.append(block);
    code = [];
    fence = undefined;
  }
  for (const line of body) {
    const marker = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
    if (fence) {
      if (marker && marker[1][0] === fence[0] && marker[1].length >= fence.length && !marker[2].trim()) {
        flushCode();
      } else {
        code.push(line);
      }
      continue;
    }
    const heading = /^ {0,3}(#{1,6})\s+(.+)$/.exec(line);
    const item = /^ {0,3}([-+*]|\d{1,9}[.)])\s+(.+)$/.exec(line);
    if (!line.trim() || marker || heading || item) flushParagraph();
    if (!item) list = undefined;
    if (marker) {
      fence = marker[1];
    } else if (heading) {
      const level = Math.min(6, 3 + heading[1].length);
      reading.append(el(`h${level}`, heading[2]));
    } else if (item) {
      const type = /^\d/.test(item[1]) ? 'ol' : 'ul';
      if (list?.localName !== type) {
        list = el(type);
        if (type === 'ol') list.start = parseInt(item[1], 10);
        reading.append(list);
      }
      list.append(el('li', item[2]));
    } else if (line.trim()) {
      paragraph.push(line);
    }
  }
  flushParagraph();
  if (fence) flushCode();
  if (!reading.childNodes.length) reading.append(el('p', 'No instructions in the package body.'));
  if (text.length > 128 * 1024 || body.length < lines.length - endOfHeader - 1) {
    reading.append(el('p', 'This reading view shows the beginning of the instructions. Open SKILL.md source for the complete text.'));
  }
  return reading;
}

function instructionDisclosure(active, current, method, params, identity) {
  const details = el('details', null, 'skill-instructions');
  const status = el('p');
  const output = el('div');
  const summary = el('summary', 'Read skill instructions');
  status.setAttribute('role', 'status');
  let loading = false, loaded = false;
  async function load() {
    if (!details.open || !current() || loading || loaded) return;
    loading = true;
    if (output.contains(document.activeElement)) summary.focus();
    status.textContent = 'Loading skill instructions…';
    output.replaceChildren();
    try {
      const reply = await rpc(active, method, params);
      if (!current() || !details.open) return;
      if (reply?.digest !== params.digest || typeof reply.text !== 'string' ||
          Object.entries(identity).some(([key, value]) => reply[key] !== value)) {
        throw new Error('The instructions did not match the selected package.');
      }
      const source = el('details');
      source.append(el('summary', 'View SKILL.md source'));
      source.addEventListener('toggle', () => {
        if (source.open && current() && source.childElementCount === 1) {
          const raw = pre(reply.text);
          raw.setAttribute('aria-label', 'Exact SKILL.md source');
          raw.tabIndex = 0;
          source.append(raw);
        }
      });
      output.append(readableInstructions(reply.text), source);
      status.textContent = '';
      loaded = true;
    } catch (error) {
      if (!current() || !details.open) return;
      status.textContent = error.message || 'Could not load the skill instructions.';
      const retry = button('Retry instructions', () => load(), 'secondary');
      output.append(retry);
    } finally { loading = false; }
  }
  details.append(summary, status, output);
  details.addEventListener('toggle', () => { if (details.open) load(); });
  return details;
}

async function openTrackedReview(item) {
  hasProposalDraft = undefined;
  const active = session, version = ++detail;
  const dialog = $('detail'), view = $('detail-content'), status = $('detail-status');
  const current = () => session === active && version === detail && dialog.open;
  const ref = { id: item.id };
  $('detail-title').textContent = `Agent review · ${item.name} ${item.version}`;
  $('status').textContent = '';
  view.replaceChildren(); status.textContent = 'Loading review context…';
  delete status.dataset.tone;
  if (!dialog.open) dialog.showModal();
  const change = async (decision, note) => {
    if (!current() || active.writing) return;
    active.writing = true;
    status.textContent = 'Recording review decision…';
    $('close').disabled = true;
    try {
      await rpc(active, 'tracked_decide', { ...ref, decision, note });
      if (current()) {
        dialog.close();
        await navigate(section);
        if (session === active) {
          const queueStatus = $('status');
          if (queueStatus.dataset.tone === 'error') {
            const failure = queueStatus.textContent;
            queueStatus.textContent = `Review decision recorded. Queue refresh failed: ${failure}`;
            queueStatus.append(button('Retry queue refresh', async () => {
              await navigate(section);
              if (session === active && queueStatus.dataset.tone !== 'error') queueStatus.textContent = 'Review decision recorded. Queue refreshed.';
            }, 'secondary'));
          } else queueStatus.textContent = 'Review decision recorded.';
        }
      }
    } catch (error) {
      if (current()) { status.textContent = error.message; status.dataset.tone = 'error'; }
    } finally { active.writing = false; $('close').disabled = false; }
  };
  try {
    const context = await rpc(active, 'tracked_review_context', ref);
    if (!current()) return;
    const manifest = el('ul', null, 'manifest-list');
    for (const [path, entry] of Object.entries(context.package.manifest)) {
      manifest.append(el('li', `${path} · ${entry.mode} · ${entry.size} B · ${entry.sha256}`));
    }
    view.append(el('p', 'Immutable package review', 'eyebrow'),
      el('p', 'The submitted digest and validation report were rechecked by the registry before this context was returned.'),
      metadata([
        ['Owner', context.submission.owner], ['Private revision', String(context.submission.revision)],
        ['Submitted by', context.submission.submitted_by], ['Submitted at', context.submission.submitted_at],
        ['Digest', context.package.digest],
      ]), instructionDisclosure(active, current, 'tracked_review_instructions', { ...ref, digest: context.package.digest },
        { id: item.id, name: item.name, version: item.version, revision: context.submission.revision }),
      el('h3', 'Package manifest'), manifest,
      el('h3', 'Validation'), pre(context.package.validation));
    if (context.comparison) {
      view.append(el('h3', 'Current reviewed comparison'),
        el('p', `Compared with ${item.name} ${context.comparison.base.version} (${context.comparison.base.digest}).`));
      const diff = context.comparison.diff;
      if (diff.diff) view.append(pre(diff.diff));
      if (diff.changed && (diff.added?.length || diff.removed?.length)) {
        const operations = [
          ...(diff.added || []).map(path => `Added file: ${path}`),
          ...(diff.removed || []).map(path => `Removed file: ${path}`),
        ];
        view.append(pre(operations.join('\n')));
      } else if (!diff.diff && diff.changed) view.append(pre('Files changed; rendered text diff is unavailable.'));
      else if (!diff.changed) view.append(pre('No content changes.'));
    } else {
      view.append(el('h3', 'Current reviewed comparison'),
        el('p', 'No reviewed global release exists for this skill.'));
    }
    view.append(button('Download submitted package', () => downloadBundle(active, current, 'tracked_review_package', ref,
      `${item.name}-${item.version}.tar.gz`, status), 'secondary'));
    if (context.submission.status === 'pending') {
      action(view, 'Approve and publish globally', [['Review note', 'textarea']], ([note]) => change('approve', note), 'primary');
      action(view, 'Reject submitted version', [['Review note', 'textarea']], ([note]) => change('reject', note), 'danger');
    } else {
      view.append(el('h3', `Decision: ${context.submission.status === 'reviewed' ? 'Approved' : 'Rejected'}`),
        metadata([['Reviewer', context.submission.reviewer || 'Unknown'], ['Decision note', context.submission.note || 'No note provided.']]));
    }
    status.textContent = '';
  } catch (error) {
    if (current()) { status.textContent = error.message; status.dataset.tone = 'error'; }
  }
}

function action(parent, label, fields, execute, tone = 'primary', setup) {
  const details = el('details'), form = el('form', null, 'action');
  details.append(el('summary', label), form);
  const inputs = fields.map(spec => field(form, ...spec));
  const defaults = inputs.map(input => input.value);
  const archive = inputs.find(input => input.type === 'file');
  if (archive) archive.accept = '.tar.gz,.tgz';
  const confirm = field(form, 'Confirm this registry change', 'checkbox', true);
  const submit = el('button', label, tone);
  form.append(submit); parent.append(details);
  const read = () => inputs.map(input => input.type === 'file' ? input.files[0] : input.value.trim());
  const update = setup?.(form, submit, read);
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    if (!confirm.checked || submit.disabled || !form.reportValidity()) return;
    const submitted = read();
    const upload = archive && {
      input: archive,
      file: archive.files[0],
      matches: () => read().every((value, i) => value === submitted[i]),
      mayMoveFocus: () => [submit, archive, document.body].includes(document.activeElement),
    };
    confirm.checked = false;
    submit.disabled = true;
    try { await execute(submitted, upload); }
    finally { submit.disabled = false; update?.(); }
  });
  return () => confirm.checked || inputs.some((input, i) =>
    input.type === 'file' ? input.files.length > 0 : input.value !== defaults[i]);
}

async function uploadReceiptLabel(bytes) {
  if (!window.crypto?.subtle || !window.crypto.randomUUID) return;
  const hash = await window.crypto.subtle.digest('SHA-256', bytes);
  const archive = Array.from(new Uint8Array(hash), byte => byte.toString(16).padStart(2, '0')).join('');
  return {attempt: window.crypto.randomUUID(), archive};
}

function matchesUploadReceipt(result, request, method, requireLabel) {
  const proposal = method === 'propose';
  const source = proposal ? result?.source : result?.provenance?.source;
  const actor = proposal ? result?.submitted_by : result?.provenance?.submitted_by;
  const expected = request.source;
  const label = source?.upload_receipt;
  if (requireLabel || label) {
    if (!expected?.upload_receipt || label?.attempt !== expected.upload_receipt.attempt ||
        label?.archive !== expected.upload_receipt.archive) return false;
  }
  if (actor?.authenticated !== true || !actor.actor ||
      !/^sha256:[0-9a-f]{64}$/.test(result?.digest) ||
      source?.uri !== expected?.uri || source?.revision !== expected?.revision) return false;
  if (proposal) return Boolean(result.id) && result.skill === request.skill &&
    result.base_version === request.base_version && result.rationale === request.rationale;
  return Boolean(result.name) && result.version === request.version && result.changelog === request.changelog &&
    result.provenance.origin?.type === 'submission';
}

async function readUploadReceipt(active, method, request) {
  if (!request.source?.upload_receipt) return;
  let rows, lookup;
  if (method === 'propose') {
    const proposals = await rpc(active, 'list_proposals', {skill: request.skill});
    rows = proposals.filter(row => row.skill === request.skill &&
      row.base_version === request.base_version && row.rationale === request.rationale);
    lookup = async row => {
      const receipt = await rpc(active, 'proposal', {proposal_id: row.id});
      return receipt.id === row.id && receipt.digest === row.digest ? receipt : null;
    };
  } else {
    const skills = await rpc(active, 'list_skills', {include_unreviewed: true});
    rows = skills.filter(row => row.versions.some(release => release.version === request.version));
    lookup = async row => {
      const receipt = await rpc(active, 'release', {name: row.name, version: request.version});
      return receipt.name === row.name ? receipt : null;
    };
  }
  let match;
  for (let i = 0; i < rows.length; i += 8) {
    const receipts = await Promise.all(rows.slice(i, i + 8).map(lookup));
    for (const receipt of receipts.filter(record => matchesUploadReceipt(record, request, method, true))) {
      if (match) return;
      match = receipt;
    }
  }
  return match;
}

function packageAction(parent, label, fields, {active, current, status, method, name, metadata, refresh}) {
  const scopeFor = request => `${method}:${name ?? request.version}`;
  const notify = () => active.updateUploadForm[method]?.();
  const resultMessage = result => method === 'propose'
    ? `Proposal ${result.id} submitted for review. Open Proposals to follow it.`
    : `${result.name} ${result.version} submitted for review. Select Include unreviewed to find it.`;
  const uncertain = 'The registry may have received the earlier submission. Check submission status before retrying.';
  const manual = 'Ask a registry operator to verify the earlier submission before trying again. If you reconnect or reload, make that check before resubmitting.';
  let submitting = false, ownAttempt, ownDraft, reconciledDraft, focusCheck, reportRejection;
  const hasDraft = action(parent, label, fields, async (values, draft) => {
    const request = metadata(values);
    const scope = scopeFor(request);
    if (!current() || active.writing || active.uncertainUploads.has(scope)) return;
    active.writing = submitting = true;
    reportRejection();
    if (name) $('close').disabled = true;
    status.textContent = 'Submitting package…';
    let attempt;
    try {
      const bytes = await readPackage(draft.file);
      const signature = JSON.stringify(request);
      const receiptLabel = await uploadReceiptLabel(bytes).catch(() => undefined);
      if (!current()) return;
      const recovered = active.reconciledUploads.get(scope)?.find(entry =>
        entry.signature === signature && entry.archive === receiptLabel?.archive);
      if (recovered) {
        reconciledDraft = draft;
        status.textContent = `Already in the registry. ${recovered.message}`;
        return;
      }
      if (receiptLabel) request.source = {...request.source, upload_receipt: receiptLabel};
      const package_b64 = encodePackage(bytes);
      attempt = {request, signature, archive: receiptLabel?.archive, warning: uncertain};
      const result = await rpc(active, method, {...request, package_b64});
      if (!matchesUploadReceipt(result, request, method, false)) throw new Error('Missing submission receipt.');
      attempt = undefined;
      if (!current()) return;
      const message = resultMessage(result);
      if (draft.matches()) await refresh(message);
      else status.textContent = `Earlier draft: ${message}`;
    } catch (error) {
      if (error instanceof PackageInputError) {
        if (current() && showPackageError(draft.input, draft.file, error, draft.mayMoveFocus)) status.textContent = '';
      } else if (attempt && !(error instanceof RegistryRejection)) {
        ownAttempt = attempt;
        ownDraft = draft;
        active.uncertainUploads.set(scope, attempt);
        if (current()) status.textContent = '';
      } else if (current() && attempt && draft.matches()) {
        const subject = method === 'submit' ? 'Release candidate' : 'Proposal';
        status.textContent = '';
        reportRejection(`${subject} was not submitted: ${error.message}`, draft);
      } else if (current()) {
        status.textContent = draft.matches() ? error.message : `Earlier draft: ${error.message}`;
      }
    } finally {
      active.writing = submitting = false;
      if (name) $('close').disabled = false;
      notify();
      if (attempt && active.uncertainUploads.get(scope) === attempt && current() &&
          document.activeElement === document.body) focusCheck();
    }
  }, 'primary', (form, submit, read) => {
    const selectedScope = () => scopeFor(metadata(read()));
    const toCheck = () => {
      const scope = selectedScope();
      if (active.uncertainUploads.has(scope)) return scope;
      if (method === 'submit') return [...active.uncertainUploads.keys()].find(key => key.startsWith('submit:'));
    };
    const rejection = el('p', null, 'action-error');
    rejection.setAttribute('role', 'alert');
    rejection.tabIndex = -1;
    rejection.hidden = true;
    reportRejection = (message, draft) => {
      rejection.textContent = message ?? '';
      rejection.hidden = !message;
      if (message && draft.mayMoveFocus()) rejection.focus();
    };
    const recovery = el('p', null, 'upload-status');
    recovery.setAttribute('role', 'status');
    let checking = false, checkedMessage = '';
    const check = button('Check submission status', async () => {
      const scope = toCheck();
      const attempt = active.uncertainUploads.get(scope);
      if (!attempt || !current()) return;
      const previousStatus = status.textContent;
      checking = true;
      check.disabled = true;
      recovery.textContent = 'Checking the registry…';
      try {
        const receipt = await readUploadReceipt(active, method, attempt.request);
        if (session !== active || active.uncertainUploads.get(scope) !== attempt) return;
        if (!receipt) {
          attempt.warning = `The registry has no confirmed receipt for the earlier submission. It may still finish. ${manual}`;
          return;
        }
        const message = resultMessage(receipt);
        const recovered = active.reconciledUploads.get(scope) ?? [];
        recovered.push({signature: attempt.signature, archive: attempt.archive, message});
        active.reconciledUploads.set(scope, recovered);
        active.uncertainUploads.delete(scope);
        if (attempt === ownAttempt) reconciledDraft = ownDraft;
        if (current()) {
          const confirmed = `Earlier draft confirmed in the registry. ${message}`;
          if (status.textContent === previousStatus && !submitting) {
            status.textContent = confirmed;
            if (document.activeElement === check) {
              status.tabIndex = -1;
              status.focus();
            }
          } else {
            checkedMessage = confirmed;
            if (document.activeElement === check) {
              recovery.tabIndex = -1;
              recovery.focus();
            }
          }
        }
      } catch {
        if (active.uncertainUploads.get(scope) === attempt) attempt.warning = `Could not check the registry. Check again when it is available. ${manual}`;
      } finally {
        checking = false;
        check.disabled = false;
        notify();
      }
    });
    focusCheck = () => { if (!check.hidden) check.focus(); };
    form.append(rejection, recovery, check);
    const update = () => {
      if (!current()) return;
      const attempt = active.uncertainUploads.get(toCheck());
      submit.disabled = submitting || active.uncertainUploads.has(selectedScope()) || Boolean(reconciledDraft?.matches());
      if (!checking) {
        const warning = attempt ? `${attempt.request.version ? `Release ${attempt.request.version}. ` : ''}${attempt.warning}` : checkedMessage;
        if (recovery.textContent !== warning) recovery.textContent = warning;
      }
      check.hidden = !attempt;
    };
    form.addEventListener('input', () => {
      reportRejection();
      update();
    });
    active.updateUploadForm[method] = update;
    update();
    return update;
  });
  return () => active.uncertainUploads.has(scopeFor({})) ? 'uncertain' : hasDraft() && !reconciledDraft?.matches();
}

function selectableCommand(label, text) {
  const row = el('div', null, 'release-command'), command = pre(text);
  command.tabIndex = 0;
  row.append(button(`Select ${label} command`, () => {
    command.focus();
    const range = document.createRange();
    range.selectNodeContents(command);
    const selection = window.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
  }), command);
  return row;
}

function releaseUpdateHelp(name, version) {
  const shellQuote = value => `'${value.replaceAll("'", "'\"'\"'")}'`;
  const skill = shellQuote(name);
  const help = el('details');
  const preview = selectableCommand('preview',
    `soulsteads-skillstore --store "$SKILLSTORE_STORE" preview ${skill} --version ${shellQuote(version)} --target "$SKILLS_DIR"`);
  help.append(el('summary', 'Preview installation and recovery'),
    preview,
    el('p', 'On the installation host, set SKILLSTORE_STORE to the registry URL or directory and SKILLS_DIR to the managed skill directory. For an authenticated registry, set SKILLSTORE_TOKEN to a catalog read token.'),
    el('p', 'Preview shows which files would be added, changed or removed. Record the current version before updating. Stop skill consumers and protect local edits first.'),
    selectableCommand('rollback', `soulsteads-skillstore rollback ${skill} "$PREVIOUS_VERSION" --target "$SKILLS_DIR"`),
    el('p', 'Restore the previous version offline from its retained snapshot. Set PREVIOUS_VERSION to the version you recorded and use the same target.'));
  help.addEventListener('toggle', () => {
    if (help.open) preview.scrollIntoView({ block: 'nearest' });
  });
  return help;
}

async function openDetail(catalog, item, targetVersion = null) {
  const active = session, version = ++detail;
  const dialog = $('detail'), view = $('detail-content'), status = $('detail-status');
  const current = () => session === active && version === detail && dialog.open;
  const name = item.name, id = item.id;
  $('detail-title').textContent = catalog ? name : `Proposal ${id}`;
  $('status').textContent = '';
  view.replaceChildren(); status.textContent = 'Loading…';
  if (!dialog.open) dialog.showModal();
  const inspect = async (method, params, output, latest = () => true) => {
    try { const data = await rpc(active, method, params); if (current() && latest()) output.replaceChildren(pre(data?.diff ?? data)); }
    catch (error) { if (current() && latest()) output.replaceChildren(el('p', error.message)); }
  };
  const refreshDetail = async (message, options) => {
    dialog.close();
    const refresh = navigate(section, options);
    const nextView = revision;
    await refresh;
    if (session === active && nextView === revision) $('status').textContent = message;
  };
  const change = async (method, params) => {
    if (!current() || active.writing) return;
    active.writing = true;
    status.textContent = 'Applying change…';
    $('close').disabled = true;
    try {
      await rpc(active, method, params);
      if (current()) await refreshDetail('Registry updated.', {focusProposal: method === 'decide_proposal' ? id : undefined});
    } catch (error) {
      if (current()) status.textContent = error.message;
    }
    finally { active.writing = false; $('close').disabled = false; }
  };
  try {
    if (!catalog) {
      const p = await rpc(active, 'proposal', { proposal_id: id });
      if (!current()) return;
      const output = el('div');
      view.append(pre(p), button('Show proposed changes', () => inspect('proposal_diff', { proposal_id: id }, output)), output);
      if (p.status === 'open' && !active.tracked.review) {
        view.append(el('p', 'Read-only: only reviewers can decide this proposal.'));
      }
      if (p.status === 'open' && active.tracked.review) {
        action(view, 'Accept and publish proposal', [['Release version', 'text', true], ['Changelog', 'textarea'], ['Review note', 'textarea']],
          ([version, changelog, note]) => change('decide_proposal', { proposal_id: id, decision: 'accept', version, changelog, note }), 'primary');
        action(view, 'Reject proposal', [['Review note', 'textarea']],
          ([note]) => change('decide_proposal', { proposal_id: id, decision: 'reject', note }), 'danger');
      }
    } else {
      const skill = await rpc(active, 'skill_info', { name });
      if (!current()) return;
      view.append(el('p', skill.description), el('h3', 'Releases'));
      const bases = skill.versions.filter(release => ['reviewed', 'withdrawn'].includes(release.status));
      if (bases.length) {
        const reviewed = skill.latest_reviewed || bases[0].version;
        hasProposalDraft = packageAction(view, 'Propose an improvement', [
          ['Base release', 'select', true, bases.map(base => [base.version, `${base.version} · ${base.status}`]), reviewed],
          packageField, ['Rationale', 'textarea', true], ...provenanceFields,
        ], {
          active, current, status, name, method: 'propose', refresh: refreshDetail,
          metadata: ([base_version, , rationale, uri, sourceRevision]) => ({
            skill: name, rationale, base_version, ...provenance(uri, sourceRevision),
          }),
        });
      }
      for (const release of skill.versions) {
        const { version, status } = release;
        const row = el('section', null, 'panel release'), output = el('div');
        const target = version === targetVersion;
        if (targetVersion) row.dataset.reviewTarget = String(target);
        if (target) { row.classList.add('release-target'); row.tabIndex = -1; }
        let inspection = 0;
        const inspectRow = (method, params) => {
          const selected = ++inspection;
          inspect(method, params, output, () => selected === inspection);
        };
        row.append(el('h4', `${version} · ${status}`), button('Release details', () =>
          inspectRow('release', { name, version })));
        row.append(button('Download release', () => downloadBundle(active, current, 'package', { name, version },
          `${name}-${version}.tar.gz`, $('detail-status'))));
        if (skill.latest_reviewed && version !== skill.latest_reviewed) row.append(button('Compare to latest reviewed', () =>
          inspectRow('diff', { name, from_version: skill.latest_reviewed, to_version: version })));
        row.append(output);
        if (status === 'reviewed') {
          row.append(instructionDisclosure(active, current, 'skill_instructions', { name, version, digest: release.digest },
            { name, version }), releaseUpdateHelp(name, version));
        }
        if (status === 'pending' && !active.tracked.review) {
          row.append(el('p', 'Read-only: only reviewers can decide this release.'));
        }
        if (status === 'pending' && active.tracked.review) for (const decision of ['approve', 'reject']) {
          action(row, decision === 'approve' ? 'Approve release' : 'Reject release', [['Review note', 'textarea']],
            ([note]) => change('review', { name, version, decision, note }), decision === 'approve' ? 'primary' : 'danger');
        }
        if (status === 'reviewed' && active.tracked.review) action(row, 'Withdraw release', [['Reason', 'textarea', true]],
          ([reason]) => change('withdraw', { name, version, reason }), 'danger');
        view.append(row);
        if (target) { row.scrollIntoView({ block: 'nearest' }); row.focus({ preventScroll: true }); }
      }
    }
    status.textContent = '';
  } catch (error) { if (current()) status.textContent = error.message; }
}
$('detail').addEventListener('cancel', (e) => { if (session?.writing) e.preventDefault(); });
reset();
restoreBrowserSession();
