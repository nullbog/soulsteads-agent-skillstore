"use strict";
const $ = (id) => document.getElementById(id);
const tabs = [...$('tabs').querySelectorAll('button')];
let session, section, revision = 0, detail = 0;
let hasProposalDraft;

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
  return input;
}
function pre(value) {
  return el('pre', typeof value === 'string' ? value : JSON.stringify(value, null, 2));
}
class RpcRejection extends Error {}

async function rpc(active, method, params = {}) {
  if (session !== active) throw new Error('Disconnected.');
  const res = await fetch('/v1/rpc', {
    method: 'POST', credentials: 'omit', cache: 'no-store', redirect: 'error',
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${active.token}` },
    body: JSON.stringify({ method, params }), signal: active.controller.signal,
  });
  if (res.status === 401 || res.status === 403) {
    throw new RpcRejection('Access denied. Check your token and role.');
  }
  const data = await res.json();
  if (!res.ok || !data.ok) {
    const message = data.message || `Request failed (${res.status}).`;
    if (data.ok === false && [400, 404, 409, 413, 422].includes(res.status)) {
      throw new RpcRejection(message);
    }
    throw new Error(message);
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
$('connect').addEventListener('submit', async (e) => {
  e.preventDefault();
  const token = $('token').value.trim();
  if (!token || session) return;
  if (!/^[\x21-\x7e]+$/.test(token)) {
    $('status').textContent = 'Enter a valid access token.';
    $('token').focus();
    return;
  }
  const focusInConnect = () => document.activeElement === document.body
    || $('connect-panel').contains(document.activeElement);
  const active = { token, controller: new AbortController(),
    catalogFilters: { query: '', include_unreviewed: false },
    proposalFilters: { query: '', openOnly: true } };
  session = active;
  $('token').value = '';
  $('submit').disabled = true;
  $('status').textContent = 'Connecting…';
  try {
    active.info = await rpc(active, 'info');
    active.tracked = await rpc(active, 'tracked_access');
    if (session !== active) return;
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
});
$('disconnect').addEventListener('click', () => { reset(); $('token').focus(); });
function mayCloseDetail() {
  if (session?.writing) return false;
  return !hasProposalDraft?.() || window.confirm('Discard this unsent improvement proposal?');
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
for (const tab of tabs) tab.addEventListener('click', () => navigate(tab.dataset.section));

async function navigate(next, {focusProposal} = {}) {
  section = next;
  const active = session, version = ++revision;
  const current = () => session === active && version === revision;
  const view = $('view'), status = $('status');
  view.replaceChildren(el('h2', { catalog: 'Global skill catalog', administration: 'Reviewer administration',
    proposals: 'Proposal queue', activity: 'Activity', registry: 'Registry', tracked: 'Agent skills',
    'tracked-review': 'Submitted skill versions' }[next]));
  status.textContent = '';
  delete status.dataset.tone;
  for (const tab of tabs) tab.setAttribute('aria-pressed', String(tab.dataset.section === next));
  if (next === 'administration') {
    if (!active.tracked.review) {
      status.textContent = 'Reviewer administration is not available for this token.';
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
        if (catalog && q && !items.length) {
          const empty = el('div', null, 'panel card');
          empty.append(el('h3', 'No matching skills'),
            el('p', 'Try a different search, or clear the filters to return to the default catalog.'),
            button('Clear filters', () => {
              form.reset();
              query.focus();
              form.requestSubmit(submit);
            }, 'primary'));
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

async function encodePackage(file) {
  if (!file?.size) throw new Error('Choose a non-empty skill package.');
  if (file.size > 24 * 1024 * 1024) throw new Error('Package too large (24 MiB maximum).');
  const bytes = new Uint8Array(await file.arrayBuffer());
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
  action(view, 'Submit release candidate', [packageField, ['Release version', 'text', true],
    ...provenanceFields, ['Changelog', 'textarea']], async ([file, version, uri, revision, changelog], {showError}) => {
    if (!current() || active.writing) return;
    active.writing = true;
    status.textContent = 'Submitting package…';
    let started = false;
    try {
      const package_b64 = await encodePackage(file);
      if (!current()) return;
      started = true;
      const result = await rpc(active, 'submit', { package_b64, version, changelog, ...provenance(uri, revision) });
      if (current()) {
        const refresh = navigate('catalog');
        const nextView = revisionCounter();
        await refresh;
        if (session === active && nextView === revisionCounter()) {
          status.textContent = `${result.name} ${result.version} submitted for review. Select Include unreviewed to find it.`;
        }
      }
    } catch (error) {
      if (current()) {
        status.textContent = '';
        if (!started || error instanceof RpcRejection) {
          showError(`Release candidate was not submitted: ${error.message}`);
        } else {
          showError(`Could not confirm submission for version ${version}. Check the catalog with Include unreviewed before retrying.`);
        }
      }
    } finally { active.writing = false; }
  }, 'primary', {errorId: 'release-upload-error'});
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
  view.append(el('p', 'Save a new version without publishing it. Submit an exact revision for global review.'), editor, list);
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
            history.replaceChildren();
            await trackedPages({ active, current: visible, target: history, status, method: 'tracked_history',
              params: { ...scope, name: item.name }, cursor: row => ({ before_revision: row.revision }),
              label: 'Load older revisions', empty: 'No revisions found.',
              onPage: (rows, first) => {
                if (first && rows.length && owns()) {
                  item.revision = rows[0].revision;
                  headLabel.textContent = `Revision ${item.revision}`;
                }
              }, render: r => {
                const spec = { ...scope, name: r.name, revision: r.revision }, row = el('section', null, 'panel release');
                row.append(el('h4', `Revision ${r.revision}`), el('p', `Saved by ${r.saved_by} · ${r.saved_at}`),
                  button('Download revision', () => downloadBundle(active, visible, 'tracked_package', spec,
                    `${r.name}-r${r.revision}.tar.gz`, status)));
                action(row, 'Submit for global review', [['Global version', 'text', true]], async ([version]) => {
                  if (!visible() || active.writing) return;
                  active.writing = true;
                  try {
                    const result = await rpc(active, 'tracked_submit', { ...spec, version });
                    if (visible()) status.textContent = `${r.name} ${version}: ${result.status}.`;
                  } catch (error) { if (visible()) status.textContent = error.message; }
                  finally { active.writing = false; }
                });
                if (r.revision < item.revision) {
                  action(row, `Restore revision ${r.revision} as new saved revision`, [], async () => {
                    if (!visible() || active.writing) return;
                    active.writing = true;
                    showHistory.disabled = true;
                    try {
                      const bundle = await rpc(active, 'tracked_package', spec);
                      if (!visible()) return;
                      showHistory.disabled = false;
                      const result = await rpc(active, 'tracked_save', {
                        ...scope, package_b64: bundle.package_b64, expected_revision: item.revision,
                      });
                      if (!owns()) return;
                      const refresh = load();
                      const readbackGeneration = generation;
                      const readback = await refresh;
                      if (current() && generation === readbackGeneration) {
                        const restored = result.revision === item.revision
                          ? `Revision ${r.revision} already matches current library content; no new revision was created.`
                          : `Restored revision ${r.revision} as revision ${result.revision}.`;
                        if (readback) status.textContent = restored;
                        else {
                          status.textContent = `${restored} Library refresh failed; the displayed list may be stale.`;
                          offerRefreshRetry(`Library refreshed after restoring revision ${r.revision}.`);
                        }
                      }
                    } catch (error) { if (visible()) status.textContent = error.message; }
                    finally { active.writing = false; showHistory.disabled = false; }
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
      const package_b64 = await encodePackage(file);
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
    } catch (error) { if (current()) status.textContent = error.message; }
    finally { active.writing = false; setEditorBusy(false); }
  });
  if (!await load() && current()) offerRefreshRetry('Library refreshed.');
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
      ]), el('h3', 'Package manifest'), manifest,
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
        el('p', 'No reviewed global release exists for this skill. Download the immutable submitted package for a first-release review.'));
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

function action(parent, label, fields, execute, tone = 'primary', {errorId} = {}) {
  const details = el('details'), form = el('form', null, 'action');
  details.append(el('summary', label), form);
  const inputs = fields.map(spec => field(form, ...spec));
  const defaults = inputs.map(input => input.value);
  for (const input of inputs) if (input.type === 'file') input.accept = '.tar.gz,.tgz';
  const confirm = field(form, 'Confirm this registry change', 'checkbox', true);
  const submit = el('button', label, tone);
  let error;
  if (errorId) {
    error = el('p', null, 'action-error');
    error.id = errorId;
    error.role = 'alert';
    error.tabIndex = -1;
    error.hidden = true;
    form.append(error);
    submit.setAttribute('aria-describedby', errorId);
    for (const input of inputs) if (input.type === 'file') input.setAttribute('aria-describedby', errorId);
    form.addEventListener('change', () => { error.hidden = true; error.textContent = ''; });
  }
  const showError = text => {
    error.textContent = text;
    error.hidden = false;
    if (document.activeElement === document.body || document.activeElement === submit) error.focus();
  };
  form.append(submit); parent.append(details);
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    if (!confirm.checked || submit.disabled || !form.reportValidity()) return;
    submit.disabled = true;
    if (error) { error.hidden = true; error.textContent = ''; }
    try { await execute(inputs.map((input) => input.type === 'file' ? input.files[0] : input.value.trim()), {showError}); }
    finally { confirm.checked = false; submit.disabled = false; }
  });
  return () => confirm.checked || inputs.some((input, i) =>
    input.type === 'file' ? input.files.length > 0 : input.value !== defaults[i]);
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
  const change = async (method, params, success = () => 'Registry updated.') => {
    if (!current() || active.writing) return;
    active.writing = true;
    status.textContent = 'Applying change…';
    $('close').disabled = true;
    try {
      const input = typeof params === 'function' ? await params() : params;
      if (!current()) return;
      const result = await rpc(active, method, input);
      if (current()) {
        dialog.close();
        const refresh = navigate(section, {focusProposal: method === 'decide_proposal' ? id : undefined});
        const nextView = revision;
        await refresh;
        if (session === active && nextView === revision) $('status').textContent = success(result);
      }
    } catch (error) { if (current()) status.textContent = error.message; }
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
        hasProposalDraft = action(view, 'Propose an improvement', [
          ['Base release', 'select', true, bases.map(base => [base.version, `${base.version} · ${base.status}`]), reviewed],
          packageField, ['Rationale', 'textarea', true], ...provenanceFields,
        ], ([base_version, file, rationale, uri, sourceRevision]) => change('propose', async () => ({
          skill: name, package_b64: await encodePackage(file), rationale,
          base_version, ...provenance(uri, sourceRevision),
        }), proposal => `Proposal ${proposal.id} submitted for review. Open Proposals to follow it.`));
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
