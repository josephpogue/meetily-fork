import { afterAll, beforeEach, describe, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const originalCore = { ...await import('@tauri-apps/api/core') };
const originalEvent = { ...await import('@tauri-apps/api/event') };
const originalContext = { ...await import('../../src/contexts/AssistantContext') };
const originalSidebar = { ...await import('../../src/components/Sidebar/SidebarProvider') };
afterAll(() => {
  mock.module('@tauri-apps/api/core', () => originalCore);
  mock.module('@tauri-apps/api/event', () => originalEvent);
  mock.module('../../src/contexts/AssistantContext', () => originalContext);
  mock.module('../../src/components/Sidebar/SidebarProvider', () => originalSidebar);
});

// Backend replies, one handler per Tauri command; each test sets what it needs.
type Handler = (args: Record<string, unknown>) => Promise<unknown>;
let handlers: Record<string, Handler> = {};
const invoke = mock(async (command: string, args?: Record<string, unknown>): Promise<unknown> => {
  const handler = handlers[command];
  if (!handler) throw new Error(`unexpected ${command}`);
  return handler(args ?? {});
});
type Listener = (event: { payload: unknown }) => void;
const active = new Set<Listener>();
const listen = mock(async (_name: string, cb: Listener) => {
  active.add(cb);
  return () => { active.delete(cb); };
});
mock.module('@tauri-apps/api/core', () => ({ invoke }));
mock.module('@tauri-apps/api/event', () => ({ listen }));
mock.module('../../src/contexts/AssistantContext', () => ({
  useAssistant: () => ({ note: { state: 'idle', markdown: '', error: null, titles: null } }),
}));
mock.module('../../src/components/Sidebar/SidebarProvider', () => ({
  useSidebar: () => ({ refetchMeetings: async () => {} }),
}));

const { MeetingNoteBar } = await import('../../src/components/MeetingDetails/MeetingNoteBar');

const TITLES = {
  byProject: { 'broadcom-pnc-bank': 'PNC - Storage Discovery 12/2/26', 'mission-control': 'MC - Storage Discovery 12/2/26' },
  noProject: 'Storage Discovery 12/2/26',
  current: 'Storage Discovery',
  keepCurrent: false,
};
function note(meetingId: string, over: Record<string, unknown> = {}) {
  return {
    meetingId, state: 'idle', markdown: '', error: null, titles: null, projects: [],
    suggestedProject: null, savedProject: null, filed: null, liveMeeting: false, meetingTitle: 'Storage Discovery',
    ...over,
  };
}
// A note in state drafting always carries no projects, no suggestion and no titles.
const drafting = (meetingId: string) => note(meetingId, { state: 'drafting' });
const ready = (meetingId: string, markdown = '## Summary\n\nStorage note.') => note(meetingId, {
  state: 'ready', markdown, titles: TITLES,
  projects: ['broadcom-pnc-bank', 'mission-control'], suggestedProject: 'broadcom-pnc-bank',
});
function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

let renderer: ReactTestRenderer;
const onFinished = mock((_title: string) => {});
async function mount(meetingId: string) {
  await act(async () => { renderer = create(<MeetingNoteBar meetingId={meetingId} onFinished={onFinished} />); });
}
async function emit(payload: unknown) {
  await act(async () => { [...active].forEach((cb) => cb({ payload })); });
}
function collect(node: unknown): string {
  if (node === null || node === undefined) return '';
  if (typeof node === 'string') return node;
  if (Array.isArray(node)) return node.map(collect).join('');
  return collect((node as { children: unknown[] | null }).children);
}
const text = () => collect(renderer.toJSON());
const button = (label: string) => renderer.root.findAllByType('button').find((b) => collect(b.children) === label);
const click = (label: string) => act(async () => { button(label)!.props.onClick(); });
const select = () => renderer.root.findByProps({ 'aria-label': 'Vault project' });
const pick = (value: string) => act(async () => { select().props.onChange({ target: { value } }); });
const calls = (command: string) => invoke.mock.calls.filter((c) => c[0] === command);

beforeEach(() => {
  handlers = {};
  invoke.mockClear();
  listen.mockClear();
  onFinished.mockClear();
  active.clear();
});

describe('F3: a redraft keeps the project Joseph picked', () => {
  const M = 'm-storage';

  async function redraftAfterPick() {
    handlers.assistant_meeting_note_get = async () => ready(M);
    handlers.assistant_meeting_note_save = async () => ({ notePath: '/v/n.md', project: 'mission-control' });
    await mount(M);
    await pick('mission-control');
    expect(select().props.value).toBe('mission-control');
    await emit(drafting(M));
    expect(text()).toContain('Drafting note...');
    await emit(ready(M));
  }

  test('Joseph picks mission-control, a redraft lands: the select still shows mission-control', async () => {
    await redraftAfterPick();
    expect(select().props.value, 'Joseph would see the Vault project select back on "No project" after the redraft, not his pick mission-control').toBe('mission-control');
  });

  test('Joseph picks mission-control, a redraft lands, he presses Save: the note is saved under mission-control', async () => {
    await redraftAfterPick();
    await click('Save');
    expect(calls('assistant_meeting_note_save')).toHaveLength(1);
    expect(
      (calls('assistant_meeting_note_save')[0][1] as { project: unknown }).project,
      'Joseph would see his note filed with no project instead of mission-control, without being told',
    ).toBe('mission-control');
  });

  test('with no pick, the same redraft still ends on the suggestion broadcom-pnc-bank', async () => {
    handlers.assistant_meeting_note_get = async () => ready(M);
    handlers.assistant_meeting_note_save = async () => ({ notePath: '/v/n.md', project: 'broadcom-pnc-bank' });
    await mount(M);
    await emit(drafting(M));
    await emit(ready(M));
    expect(select().props.value, 'Joseph would see the suggestion dropped after a redraft').toBe('broadcom-pnc-bank');
    await click('Save');
    expect((calls('assistant_meeting_note_save')[0][1] as { project: unknown }).project).toBe('broadcom-pnc-bank');
  });
});

describe('F4: the draft reply lands after the ready event', () => {
  const M = 'm-dennis';
  const DENNIS = '## Summary\n\nDennis note.';

  test('event drafting, event ready, then the held drafting reply: the bar still shows the preview with Save and Discard', async () => {
    handlers.assistant_meeting_note_get = async () => note(M);
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_draft = () => reply.promise;
    await mount(M);
    await click('Draft note');
    expect(calls('assistant_meeting_note_draft')[0][1]).toEqual({ meetingId: M });
    await emit(drafting(M));
    await emit(ready(M, DENNIS));
    expect(text()).toContain('Dennis note.');
    await act(async () => { reply.resolve(drafting(M)); });
    expect(text(), 'Joseph would see "Drafting note..." with the finished preview gone').not.toContain('Drafting note...');
    expect(text(), 'Joseph would see no Dennis preview after the reply landed late').toContain('Dennis note.');
    expect(button('Save'), 'Joseph would have no Save button').toBeDefined();
    expect(button('Discard'), 'Joseph would have no Discard button').toBeDefined();
  });

  test('after the late reply, Save files under the suggested project', async () => {
    handlers.assistant_meeting_note_get = async () => note(M);
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_draft = () => reply.promise;
    handlers.assistant_meeting_note_save = async () => ({ notePath: '/v/n.md', project: 'broadcom-pnc-bank' });
    await mount(M);
    await click('Draft note');
    await emit(drafting(M));
    await emit(ready(M, DENNIS));
    await act(async () => { reply.resolve(drafting(M)); });
    expect(button('Save'), 'Joseph would have no Save button after the late reply').toBeDefined();
    await click('Save');
    expect(calls('assistant_meeting_note_save')[0][1]).toMatchObject({ meetingId: M, project: 'broadcom-pnc-bank' });
  });

  test('unchanged: a draft refusal shows its text under Draft note', async () => {
    handlers.assistant_meeting_note_get = async () => note(M);
    handlers.assistant_meeting_note_draft = async () => { throw 'This meeting has no transcript to draft from.'; };
    await mount(M);
    await click('Draft note');
    expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toBe('This meeting has no transcript to draft from.');
    expect(text()).toContain('Draft note');
    expect(text()).not.toContain('Drafting note...');
  });

  test('unchanged: a reply alone, with no event yet, moves the bar to Drafting note...', async () => {
    handlers.assistant_meeting_note_get = async () => note(M);
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_draft = () => reply.promise;
    await mount(M);
    await click('Draft note');
    expect(text()).not.toContain('Drafting note...');
    await act(async () => { reply.resolve(drafting(M)); });
    expect(text()).toContain('Drafting note...');
    expect(button('Save')).toBeUndefined();
  });

  test('unchanged: the drafting event then the reply (no ready yet) still shows Drafting note..., and a later ready event shows the preview', async () => {
    handlers.assistant_meeting_note_get = async () => note(M);
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_draft = () => reply.promise;
    await mount(M);
    await click('Draft note');
    await emit(drafting(M));
    await act(async () => { reply.resolve(drafting(M)); });
    expect(text()).toContain('Drafting note...');
    await emit(ready(M, DENNIS));
    expect(text()).toContain('Dennis note.');
    expect(button('Save')).toBeDefined();
  });
});
