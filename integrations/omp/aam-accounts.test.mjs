import assert from 'node:assert/strict';
import test from 'node:test';
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import {
  bridgedModels,
  classifySubmittedError,
  connectedAccounts,
  persistFailureCause,
  createOutageReporter,
  fetchBridgeModels,
  isConnectionRefused,
  probeBridge,
  projectModels,
  registerOutageHooks,
  isAdmissionRejection,
  waitForAdmission,
  billingMode,
  lastAdmission,
} from './aam-accounts.js';

const rows = [
  { id: 'openai-codex/gpt-6-astra', owned_by: 'openai-codex', display_name: 'GPT-6 Astra', context_length: 272000, max_output_tokens: 128000, input_modalities: ['text', 'image'] },
  { id: 'anthropic/claude-fable-5-1', owned_by: 'anthropic', context_length: 200000 },
  { id: 'openai-codex/gpt-image-2', owned_by: 'openai-codex' },
];

test('bridge rows become the Ojak provider roster without the upstream prefix', () => {
  const models = bridgedModels(rows, 'openai-codex');
  assert.deepEqual(models.map(model => model.id), ['gpt-6-astra', 'gpt-image-2']);
  assert.equal(models[0].contextWindow, 272000);
  assert.deepEqual(models[0].input, ['text', 'image']);
  // 다른 공급자 행과 잘못된 응답은 무시한다.
  assert.deepEqual(bridgedModels(null, 'openai-codex'), []);
});

test('Astra keeps selectable Codex efforts without a bundled model, including after a cache upgrade', () => {
  for (const id of ['gpt-6.2-astra', 'gpt-6.3-astra']) {
    const [fresh] = bridgedModels([{
      owned_by: 'openai-codex', id: `openai-codex/${id}`,
      supported_reasoning_levels: ['low', 'high', 'ultra'], default_reasoning_level: 'low',
    }], 'openai-codex');
    assert.equal(fresh.reasoning, true);
    assert.deepEqual(fresh.thinking.efforts, ['low', 'high']);
    assert.equal(fresh.thinking.defaultLevel, 'low');
    for (const row of [fresh, { id, reasoning: false }]) {
      const [projected] = projectModels([{ ...row, provider: 'ojak-codex' }], 'ojak-codex', 'openai-codex');
      assert.equal(projected.thinking.mode, 'effort');
      assert.ok(projected.thinking.efforts.includes('high'));
      assert.ok(!projected.thinking.efforts.includes('ultra'));
      if (row === fresh) assert.deepEqual(projected.thinking, fresh.thinking);
    }
  }
  assert.equal(bridgedModels(rows, 'openai-codex')[1].reasoning, false);
});

test('upstream catalog rows win when present, and bridge rows survive when upstream has not loaded yet', () => {
  const bridged = bridgedModels(rows, 'openai-codex').map(model => ({ ...model, provider: 'ojak-codex' }));
  // 시작 직후: 원래 공급자에는 이미지 모델뿐. 채팅 모델은 브릿지 목록으로 남아야 한다(이번 버그).
  const early = projectModels([{ id: 'gpt-image-2', provider: 'openai-codex', cost: { input: 1 } }, ...bridged], 'ojak-codex', 'openai-codex');
  const ojak = early.filter(model => model.provider === 'ojak-codex');
  assert.deepEqual(ojak.map(model => model.id).sort(), ['gpt-6-astra', 'gpt-image-2']);
  assert.deepEqual(ojak.find(model => model.id === 'gpt-image-2').cost, { input: 1 });
  // 원래 공급자 목록이 다 들어오면 같은 id는 원래 공급자 정보로 바뀐다.
  const late = projectModels([{ id: 'gpt-6-astra', provider: 'openai-codex', thinking: ['high'] }, ...bridged], 'ojak-codex', 'openai-codex');
  assert.deepEqual(late.filter(model => model.provider === 'ojak-codex' && model.id === 'gpt-6-astra').map(model => model.thinking), [['high']]);
});

const refused = () => Object.assign(new TypeError('fetch failed'), { cause: Object.assign(new Error('connect ECONNREFUSED 127.0.0.1:4020'), { code: 'ECONNREFUSED' }) });

test('only a refused TCP connection counts as a refusal, however the runtime reports it', () => {
  assert.equal(isConnectionRefused(refused()), true);
  assert.equal(isConnectionRefused(Object.assign(new Error('Unable to connect'), { code: 'ConnectionRefused' })), true);
  assert.equal(isConnectionRefused('connect ECONNREFUSED 127.0.0.1:4020'), true);
  assert.equal(isConnectionRefused(Object.assign(new Error('The operation timed out'), { name: 'TimeoutError' })), false);
  assert.equal(isConnectionRefused(Object.assign(new Error('Unable to connect'), { code: 'ETIMEDOUT' })), false);
  assert.equal(isConnectionRefused(new Error('Unable to connect')), false);
  assert.equal(isConnectionRefused(new Error('auth-gateway 401: unauthorized')), false);
  assert.equal(isConnectionRefused(undefined), false);
});

test('probe treats any HTTP answer as reachable and only a refusal as down', async () => {
  const answer = status => async () => new Response('{}', { status });
  assert.equal(await probeBridge(answer(200)), 'up');
  assert.equal(await probeBridge(answer(401)), 'up');
  assert.equal(await probeBridge(answer(503)), 'up');
  assert.equal(await probeBridge(async () => { throw refused(); }), 'down');
  assert.equal(await probeBridge(async () => { throw Object.assign(new Error('timeout'), { name: 'TimeoutError' }); }), 'unknown');
});

test('bridge requests attribute refusals to the bridge and leave every other failure alone', async () => {
  const original = refused();
  await assert.rejects(connectedAccounts('t', 'anthropic', async () => { throw original; }), error => {
    assert.equal(error.name, 'BridgeUnreachableError');
    assert.equal(error.cause, original);
    return true;
  });
  await assert.rejects(fetchBridgeModels('t', 'anthropic', async () => { throw original; }), error => error.name === 'BridgeUnreachableError');
  const other = new Error('socket hang up');
  await assert.rejects(connectedAccounts('t', 'anthropic', async () => { throw other; }), error => error === other);
  // HTTP 응답은 브릿지에 닿은 것이다. 인증 거절은 연결 문제로 둔갑하지 않는다.
  await assert.rejects(connectedAccounts('t', 'anthropic', async () => new Response('no', { status: 401 })), error => error.name === 'Error' && /401/.test(error.message));
  assert.equal(await connectedAccounts('t', 'anthropic', async () => Response.json({ providers: [{ provider: 'anthropic', accounts: 2 }] })), 2);
});

function hooks(states) {
  const handlers = new Map();
  const pi = { on: (name, handler) => handlers.set(name, handler) };
  const notices = [];
  let probes = 0;
  const outage = createOutageReporter(async () => { probes += 1; return typeof states === 'function' ? states() : states; });
  registerOutageHooks(pi, outage);
  const ctx = { model: { provider: 'ojak-claude' }, ui: { notify: (message, level) => notices.push({ message, level }) } };
  const fire = (name, event, context = ctx) => handlers.get(name)(event, context);
  const flush = async () => { for (let i = 0; i < 4; i += 1) await new Promise(resolve => setImmediate(resolve)); };
  return { fire, flush, notices, probes: () => probes };
}
const failed = (errorMessage = 'connect ECONNREFUSED 127.0.0.1:4020', stopReason = 'error') => ({ message: { role: 'assistant', provider: 'ojak-claude', stopReason, errorMessage } });

test('one outage notifies once however many failures and retries report it', async () => {
  const h = hooks('down');
  h.fire('message_end', failed());
  h.fire('message_end', failed());
  h.fire('auto_retry_start', { errorMessage: 'connect ECONNREFUSED 127.0.0.1:4020' });
  await h.flush();
  h.fire('message_end', failed());
  await h.flush();
  assert.equal(h.notices.length, 1);
  assert.equal(h.notices[0].level, 'error');
  assert.equal(h.probes(), 1);
});

test('a real response ends the outage so the next one is reported again', async () => {
  const h = hooks('down');
  h.fire('message_end', failed());
  await h.flush();
  h.fire('after_provider_response', { status: 401 });
  h.fire('message_end', failed());
  await h.flush();
  assert.equal(h.notices.length, 2);
  // 성공한 응답과 omp 재시도 성공도 복구로 센다.
  h.fire('message_end', { message: { role: 'assistant', provider: 'ojak-claude', stopReason: 'stop' } });
  h.fire('message_end', failed());
  await h.flush();
  assert.equal(h.notices.length, 3);
  h.fire('auto_retry_end', { success: true });
  h.fire('message_end', failed());
  await h.flush();
  assert.equal(h.notices.length, 4);
});

test('a refusal-looking error is not blamed on the bridge unless the bridge is really refusing', async () => {
  for (const state of ['up', 'unknown']) {
    const h = hooks(state);
    h.fire('message_end', failed('auth-gateway 502: upstream connection refused'));
    await h.flush();
    assert.deepEqual(h.notices, []);
  }
  // 'up'은 복구 증거다. 이어서 정말 꺼지면 새 중단으로 알린다.
  let state = 'up';
  const h = hooks(() => state);
  h.fire('message_end', failed());
  await h.flush();
  state = 'down';
  h.fire('message_end', failed());
  await h.flush();
  assert.equal(h.notices.length, 1);
});

test('cancellation, other errors and non-Ojak models never reach the probe', async () => {
  const h = hooks('down');
  h.fire('message_end', failed('connect ECONNREFUSED 127.0.0.1:4020', 'aborted'));
  h.fire('message_end', failed('auth-gateway 401: unauthorized'));
  h.fire('message_end', failed('rate_limit_error: slow down'));
  h.fire('message_end', { message: { role: 'user', provider: 'ojak-claude', stopReason: 'error', errorMessage: 'ECONNREFUSED' } });
  h.fire('message_end', { message: { role: 'assistant', provider: 'anthropic', stopReason: 'error', errorMessage: 'ECONNREFUSED' } }, { model: { provider: 'anthropic' }, ui: { notify: () => assert.fail('notified') } });
  h.fire('auto_retry_start', { errorMessage: 'ECONNREFUSED' }, { model: { provider: 'openai-codex' }, ui: { notify: () => assert.fail('notified') } });
  await h.flush();
  assert.equal(h.probes(), 0);
  assert.deepEqual(h.notices, []);
});

test('nothing is shown after the session shuts down, and a throwing UI cannot break the hook', async () => {
  const h = hooks('down');
  h.fire('message_end', failed(), { model: { provider: 'ojak-codex' }, ui: { notify: () => { throw new Error('ui gone'); } } });
  await h.flush();
  h.fire('session_shutdown', {});
  h.fire('after_provider_response', {});
  h.fire('message_end', failed());
  await h.flush();
  assert.deepEqual(h.notices, []);
});

test('only an explicit pre-upstream admission rejection permits replay', () => {
  const error = { type: 'admission_wait', code: 'BRIDGE_RESOURCE_PRESSURE', submitted: false };
  assert.equal(isAdmissionRejection(503, { error }), true);
  assert.equal(isAdmissionRejection(503, { error: { ...error, submitted: true } }), false);
  assert.equal(isAdmissionRejection(503, { error: { ...error, submitted: undefined } }), false);
  assert.equal(isAdmissionRejection(502, { error }), false);
  assert.equal(isAdmissionRejection(503, { error: { ...error, type: 'upstream_error' } }), false);
  assert.equal(isAdmissionRejection(503, { error: { ...error, code: 'BRIDGE_EXECUTION_UNKNOWN' } }), false);
});

test('a submitted provider refusal keeps its explanation and vetoes automatic recovery', () => {
  const error = { stopDetails: { type: 'refusal', category: 'cyber' }, errorMessage: 'Refusal (cyber): request blocked' };
  assert.equal(classifySubmittedError(error), 'rejected');
  assert.equal(error.errorMessage, 'Refusal (cyber): request blocked');
  assert.equal(error.errorType, 'refusal');
  assert.equal(error.errorCode, 'BRIDGE_ADMISSION_STOPPED');
});

test('an interrupted stream is not a provider refusal, even if its error text mentions one', () => {
  const error = { errorMessage: 'connection refused' };
  assert.equal(classifySubmittedError(error), 'unknown');
  assert.equal(error.errorCode, 'BRIDGE_EXECUTION_UNKNOWN');
});

test('primary and ownerless advisor streams preserve terminal outcomes without replaying the POST', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'ojak-stream-'));
  const priorHome = process.env.AAM_HOME;
  t.after(() => {
    if (priorHome === undefined) delete process.env.AAM_HOME;
    else process.env.AAM_HOME = priorHome;
    rmSync(dir, { recursive: true, force: true });
  });
  process.env.AAM_HOME = dir;
  writeFileSync(join(dir, 'bridge.token'), 'test');
  // Load the unmodified extension through its public entry point, with only the native SDK substituted.
  copyFileSync(new URL('./aam-accounts.js', import.meta.url), join(dir, 'extension.mjs'));
  const sdk = join(dir, 'node_modules', '@oh-my-pi', 'pi-ai');
  mkdirSync(sdk, { recursive: true });
  writeFileSync(join(sdk, 'package.json'), JSON.stringify({ type: 'module', exports: './index.js' }));
  writeFileSync(join(sdk, 'index.js'), `
    export class AssistantMessageEventStream {
      events = [];
      finished = new Promise((resolve, reject) => { this.end = resolve; this.fail = reject; });
      trackLocalWork(work) { return work; }
      forwardLocalWorkFrom() {}
      push(event) { this.events.push(event); }
    }
    export async function* streamSimple(model, context, options) {
      const response = await options.fetch(model.baseUrl, { method: 'POST' });
      yield await response.json();
    }
  `);
  const { default: register } = await import(pathToFileURL(join(dir, 'extension.mjs')));
  const handlers = new Map(), providers = new Map(), entries = [];
  await register({
    on: (name, fn) => handlers.set(name, fn), registerCommand() {},
    registerProvider: (name, provider) => providers.set(name, provider),
    appendEntry: (customType, data) => entries.push({ id: String(entries.length), type: 'custom', customType, data }),
  });
  for (const [phase, error, code] of [
    ['rejected', { stopDetails: { type: 'refusal' }, errorMessage: 'Refusal (cyber)' }, 'BRIDGE_ADMISSION_STOPPED'],
    ['unknown', { errorMessage: 'stream interrupted' }, 'BRIDGE_EXECUTION_UNKNOWN'],
  ]) {
    entries.length = 0;
    const persisted = [];
    const ctx = {
      providerSessionId: phase,
      sessionManager: { getSessionId: () => phase, getBranch: () => entries, getEntries: () => entries },
      persistSession: async () => { persisted.push(entries.at(-1).data.phase); },
    };
    handlers.get('session_start')({}, ctx);
    let posts = 0;
    const provider = providers.get('ojak-claude');
    const output = provider.streamSimple({ id: 'fixture', provider: 'ojak-claude', baseUrl: provider.baseUrl }, {}, {
      requestKind: 'primary', sessionId: phase, fetch: async (url, init) => {
        if (url.endsWith('/v1/admission')) return Response.json({ version: 1, ready: true });
        assert.equal(init.method, 'POST');
        assert.equal(persisted.at(-1), 'submitted');
        posts++;
        return Response.json({ type: 'error', error });
      },
    });
    await output.finished;
    assert.deepEqual(persisted, ['queued', 'submitted', phase]);
    assert.equal(posts, 1);
    assert.equal(output.events[0].error.errorCode, code);
    if (phase === 'rejected') assert.equal(output.events[0].error.errorMessage, error.errorMessage);
    handlers.get('session_shutdown')({}, ctx);
  }
  // 저장 실패는 요청을 보내지 않고 멈추되, 원인 분류어를 남긴다. omp 원문(경로)은 내보내지 않는다.
  {
    entries.length = 0;
    const ctx = {
      providerSessionId: 'nopersist',
      sessionManager: { getSessionId: () => 'nopersist', getBranch: () => entries, getEntries: () => entries },
      persistSession: async () => { throw new Error('Session persistence requires a live session with persistent storage at /Users/someone/x.jsonl'); },
    };
    handlers.get('session_start')({}, ctx);
    let posts = 0;
    const provider = providers.get('ojak-claude');
    const output = provider.streamSimple({ id: 'fixture', provider: 'ojak-claude', baseUrl: provider.baseUrl }, {}, {
      requestKind: 'primary', sessionId: 'nopersist', fetch: async url => {
        if (!url.endsWith('/v1/admission')) posts++;
        return Response.json({ version: 1, ready: true });
      },
    });
    const error = await output.finished.then(() => assert.fail('저장 실패인데 요청이 진행됐습니다'), failure => failure);
    assert.equal(posts, 0);
    assert.equal(error.code, 'BRIDGE_ADMISSION_STOPPED');
    assert.match(error.message, /원인: not_persistent, 단계: queued/);
    assert.doesNotMatch(error.message, /\/Users\//);
    handlers.get('session_shutdown')({}, ctx);
  }
  entries.length = 0;
  const provider = providers.get('ojak-claude');
  let posts = 0;
  const advisor = provider.streamSimple({ id: 'fixture', provider: 'ojak-claude', baseUrl: provider.baseUrl }, {}, {
    requestKind: 'ephemeral', fetch: async (url, init) => {
      if (url.endsWith('/v1/admission')) return Response.json({ version: 1, ready: true });
      assert.equal(init.method, 'POST');
      posts++;
      return Response.json({ type: 'error', error: { stopDetails: { type: 'refusal' }, errorMessage: 'Refusal (cyber)' } });
    },
  });
  await advisor.finished;
  assert.equal(posts, 1);
  assert.equal(entries.length, 0);
  assert.equal(advisor.events[0].error.errorMessage, 'Refusal (cyber)');
  assert.equal(advisor.events[0].error.errorCode, 'BRIDGE_ADMISSION_STOPPED');
});

test('persistence failures map to a fixed cause word without echoing omp text', () => {
  assert.equal(persistFailureCause(new Error('Session is owned by another writer')), 'owned_elsewhere');
  assert.equal(persistFailureCause(new Error('Session persistence requires an active persistent session')), 'not_persistent');
  assert.equal(persistFailureCause(new Error('Session changed while persisting')), 'session_changed');
  assert.equal(persistFailureCause(new Error('Session was not persisted')), 'not_on_disk');
  assert.equal(persistFailureCause(Object.assign(new Error('EACCES: permission denied, open /Users/a/b'), { code: 'EACCES' })), 'storage:EACCES');
  assert.equal(persistFailureCause(Object.assign(new Error('x'), { ojakCause: 'owner_changed' })), 'owner_changed');
  assert.equal(persistFailureCause(new Error('/Users/a/secret path')), 'unknown');
});

test('stock omp without the durable-session API still waits, sends once, and never replays an unknown outcome', async t => {
  const dir = mkdtempSync(join(tmpdir(), 'ojak-stock-'));
  const priorHome = process.env.AAM_HOME;
  t.after(() => {
    if (priorHome === undefined) delete process.env.AAM_HOME;
    else process.env.AAM_HOME = priorHome;
    rmSync(dir, { recursive: true, force: true });
  });
  process.env.AAM_HOME = dir;
  writeFileSync(join(dir, 'bridge.token'), 'test');
  copyFileSync(new URL('./aam-accounts.js', import.meta.url), join(dir, 'extension.mjs'));
  const sdk = join(dir, 'node_modules', '@oh-my-pi', 'pi-ai');
  mkdirSync(sdk, { recursive: true });
  // 원본 omp가 내보내는 오류 분류 모듈. "취소됨" 분류(Abort)는 재시도·모델 fallback 대상이 아니다.
  writeFileSync(join(sdk, 'package.json'), JSON.stringify({ type: 'module', exports: { '.': './index.js', './error': './error.js' } }));
  writeFileSync(join(sdk, 'error.js'), `
    export const Flag = { Class: 0x1000, Abort: 0x08000000 };
    export const create = (...flags) => flags.reduce((bits, flag) => bits | flag, Flag.Class);
  `);
  writeFileSync(join(sdk, 'index.js'), `
    export class AssistantMessageEventStream {
      events = [];
      finished = new Promise((resolve, reject) => { this.end = resolve; this.fail = reject; });
      trackLocalWork(work) { return work; }
      forwardLocalWorkFrom() {}
      push(event) { this.events.push(event); }
    }
    export async function* streamSimple(model, context, options) {
      const response = await options.fetch(model.baseUrl, { method: 'POST' });
      yield await response.json();
    }
  `);
  const { default: register } = await import(pathToFileURL(join(dir, 'extension.mjs')));
  const handlers = new Map(), providers = new Map(), entries = [], statuses = [];
  await register({
    on: (name, fn) => handlers.set(name, fn), registerCommand() {},
    registerProvider: (name, provider) => providers.set(name, provider),
    appendEntry: (customType, data) => entries.push({ customType, data }),
  });
  // 원본 omp의 확장 context: persistSession·providerSessionId·resumePendingTurn이 없다.
  const ctx = {
    sessionManager: { getSessionId: () => 'stock', getBranch: () => [], getEntries: () => [] },
    ui: { setStatus: (_key, text) => statuses.push(text), notify() {} },
  };
  handlers.get('session_start')({}, ctx);
  const provider = providers.get('ojak-claude');
  const model = { id: 'fixture', provider: 'ojak-claude', baseUrl: provider.baseUrl };
  const run = async (responses, admission = { version: 1, ready: true }) => {
    let posts = 0;
    const billing = [];
    // 원본 omp는 요청 출처(requestKind)를 넘기지 않는다.
    const output = provider.streamSimple(model, {}, {
      sessionId: 'provider-session', fetch: async (url, init) => {
        if (url.endsWith('/v1/admission')) return Response.json(admission);
        assert.equal(init.method, 'POST');
        assert.equal(new Headers(init.headers).get('X-Ojak-Admission'), '1');
        billing.push(new Headers(init.headers).get('X-Ojak-Billing'));
        return responses[posts++]();
      },
    });
    const failure = await output.finished.then(() => undefined, error => error);
    return { posts, events: output.events, billing, failure };
  };

  const unknown = await run([() => Response.json({ type: 'error', error: { errorMessage: 'socket closed', errorStatus: 502, errorId: 502 } })]);
  assert.equal(unknown.posts, 1);
  assert.equal(unknown.events[0].error.errorCode, 'BRIDGE_EXECUTION_UNKNOWN');
  assert.equal(unknown.events[0].error.errorStatus, undefined);
  assert.equal(unknown.events[0].error.errorId, 0x08001000);

  const refused = await run([() => Response.json({ type: 'error', error: { stopDetails: { type: 'refusal' }, errorMessage: 'Refusal (cyber)', errorStatus: 400 } })]);
  assert.equal(refused.posts, 1);
  assert.equal(refused.events[0].error.errorMessage, 'Refusal (cyber)');
  assert.equal(refused.events[0].error.errorStatus, 400);

  const waited = await run([
    () => Response.json({ error: { type: 'admission_wait', submitted: false, code: 'BRIDGE_BUSY' } }, { status: 503 }),
    () => Response.json({ type: 'done', message: {} }),
  ]);
  assert.equal(waited.posts, 2);
  assert.equal(waited.events[0].type, 'done');
  assert.ok(statuses.some(text => text?.includes('대기') && !text.includes('작업 저장됨')));
  assert.equal(statuses.at(-1), undefined);
  // 구독 전용(OJAK_BILLING): 서비스가 지원을 알리지 않으면 POST 0회로 멈추고, 알리면 모든 POST에 헤더를 싣는다. 모르는 값도 POST 0회다.
  const previousBilling = process.env.OJAK_BILLING;
  try {
    process.env.OJAK_BILLING = 'subscription-only';
    const old = await run([() => Response.json({ type: 'done', message: {} })]);
    assert.equal(old.posts, 0);
    assert.equal(old.failure?.code, 'BRIDGE_ADMISSION_STOPPED');
    const strict = await run([() => Response.json({ type: 'done', message: {} })], { version: 1, ready: true, billing: ['subscription-only'] });
    assert.equal(strict.posts, 1);
    assert.deepEqual(strict.billing, ['subscription-only']);
    process.env.OJAK_BILLING = 'credits';
    const unsupported = await run([() => Response.json({ type: 'done', message: {} })], { version: 1, ready: true, billing: ['subscription-only'] });
    assert.equal(unsupported.posts, 0);
    assert.equal(unsupported.failure?.code, 'BRIDGE_ADMISSION_STOPPED');
  } finally {
    if (previousBilling === undefined) delete process.env.OJAK_BILLING;
    else process.env.OJAK_BILLING = previousBilling;
  }
  const plainRun = await run([() => Response.json({ type: 'done', message: {} })]);
  assert.deepEqual(plainRun.billing, [null], '설정이 없으면 헤더를 싣지 않는다');
  // 원본 omp에서는 대화 기록에 표식을 남기지 않는다.
  assert.equal(entries.length, 0);
});

test('billing scope: env wins, scope file matches by path, and an unreadable or malformed file fails closed', () => {
  const file = text => () => text;
  const missing = () => { throw Object.assign(new Error('missing'), { code: 'ENOENT' }); };
  const scopes = JSON.stringify({ version: 1, subscriptionOnly: ['/work/pos'] });
  assert.equal(billingMode({ env: {}, cwd: '/elsewhere', readScopes: missing }), undefined);
  assert.equal(billingMode({ env: { OJAK_BILLING: 'subscription-only' }, cwd: '/elsewhere', readScopes: missing }), 'subscription-only');
  assert.throws(() => billingMode({ env: { OJAK_BILLING: 'credits' }, readScopes: missing }), error => error.code === 'BRIDGE_ADMISSION_STOPPED');
  assert.equal(billingMode({ env: {}, cwd: '/work/pos', readScopes: file(scopes) }), 'subscription-only');
  assert.equal(billingMode({ env: {}, cwd: '/work/pos/sub/dir', readScopes: file(scopes) }), 'subscription-only');
  assert.equal(billingMode({ env: {}, cwd: '/elsewhere', requestCwd: '/work/pos/x', readScopes: file(scopes) }), 'subscription-only');
  assert.equal(billingMode({ env: {}, cwd: '/work/pos-other', readScopes: file(scopes) }), undefined, '이름만 겹치는 형제 폴더는 범위 밖');
  assert.equal(billingMode({ env: {}, cwd: '/elsewhere', readScopes: file(scopes) }), undefined);
  assert.equal(billingMode({ env: {}, cwd: '/elsewhere', readScopes: file('{not json') }), 'subscription-only');
  assert.equal(billingMode({ env: {}, cwd: '/elsewhere', readScopes: file(JSON.stringify({ version: 2, subscriptionOnly: [] })) }), 'subscription-only');
  assert.equal(billingMode({ env: {}, cwd: '/elsewhere', readScopes: file(JSON.stringify({ version: 1, subscriptionOnly: ['relative'] })) }), 'subscription-only');
  assert.equal(billingMode({ env: {}, cwd: '/elsewhere', readScopes: () => { throw Object.assign(new Error('denied'), { code: 'EACCES' }); } }), 'subscription-only');
});

test('cancellation during readiness response cannot grant admission and frees the waiter', async () => {
  for (let attempt = 0; attempt < 33; attempt++) {
    const controller = new AbortController();
    const reason = new Error('cancelled by caller');
    await assert.rejects(waitForAdmission({
      token: 'test', signal: controller.signal,
      fetchImpl: async () => {
        controller.abort(reason);
        return Response.json({ version: 1, ready: true });
      },
    }), error => error === reason);
  }
});

test('pressure wait is cancellable without another network attempt', async () => {
  const controller = new AbortController();
  let requests = 0;
  await assert.rejects(waitForAdmission({
    token: 'test', signal: controller.signal,
    fetchImpl: async () => { requests++; return Response.json({ version: 1, ready: false, reason: 'resource_pressure' }); },
    onWait: () => controller.abort(new Error('stop')),
  }), /stop/);
  assert.equal(requests, 1);
});

test('permanent admission failure and expired wait do not enter a retry loop', async () => {
  let requests = 0;
  const fetchImpl = async () => { requests++; return new Response('', { status: 401 }); };
  await assert.rejects(waitForAdmission({ token: 'test', fetchImpl }), error => error.code === 'BRIDGE_ADMISSION_STOPPED');
  assert.equal(requests, 1);
  await assert.rejects(waitForAdmission({ token: 'test', fetchImpl, deadline: 0 }), error => error.code === 'BRIDGE_ADMISSION_PAUSED');
  assert.equal(requests, 1);
});

test('queued data budget refuses excess work and cancellation returns the reservation', async () => {
  const controller = new AbortController();
  let release;
  const pending = waitForAdmission({
    token: 'test', bytes: 256 * 1024 * 1024, signal: controller.signal,
    fetchImpl: () => new Promise(resolve => { release = resolve; }),
  });
  let sent = false;
  await assert.rejects(waitForAdmission({
    token: 'test', bytes: 1, fetchImpl: async () => { sent = true; return Response.json({ version: 1, ready: true }); },
  }), error => error.code === 'BRIDGE_ADMISSION_PAUSED');
  assert.equal(sent, false);
  controller.abort(new Error('release reservation'));
  release(Response.json({ version: 1, ready: true }));
  await assert.rejects(pending, /release reservation/);
  let admitted = 0;
  await waitForAdmission({
    token: 'test', bytes: 256 * 1024 * 1024,
    fetchImpl: async () => { admitted++; return Response.json({ version: 1, ready: true }); },
  });
  assert.equal(admitted, 1);
});

test('forks and old tree branches cannot resurrect a submitted or completed job', () => {
  const queued = { id: 'entry-queued', type: 'custom', customType: 'ojak.admission.v1', data: { id: 'job', sessionId: 'owner', phase: 'queued' } };
  const current = (sessionId, branch, all = branch) => ({
    sessionManager: { getSessionId: () => sessionId, getBranch: () => branch, getEntries: () => all },
  });
  assert.equal(lastAdmission(current('owner', [queued])).phase, 'queued');
  assert.equal(lastAdmission(current('fork', [queued])), undefined);
  for (const phase of ['submitted', 'unknown', 'cancelled', 'completed']) {
    const terminal = { ...queued, id: `entry-${phase}`, data: { ...queued.data, phase } };
    assert.equal(lastAdmission(current('owner', [queued], [queued, terminal])), undefined);
    assert.equal(lastAdmission(current('owner', [queued, terminal])).phase, phase);
  }
  const newUser = { type: 'message', message: { role: 'user', content: 'new work' } };
  assert.equal(lastAdmission(current('owner', [queued, newUser])), undefined);
});
