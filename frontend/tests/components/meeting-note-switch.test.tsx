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

const A = 'm-dennis';
const B = 'm-storage';
const A_TITLE = 'PNC - Catch up w/ Dennis to discuss next customer meeting agenda';
const B_TITLE = 'Storage Discovery';
const TITLES = {
  byProject: { 'broadcom-pnc-bank': 'PNC - Storage Discovery 12/2/26' },
  noProject: 'Storage Discovery 12/2/26',
  current: B_TITLE,
  keepCurrent: false,
};
function note(over: Record<string, unknown> = {}) {
  const meetingId = (over.meetingId as string | undefined) ?? A;
  return {
    meetingId, state: 'idle', markdown: '', error: null, titles: null, projects: [],
    suggestedProject: null, savedProject: null, filed: null, liveMeeting: false,
    meetingTitle: meetingId === A ? A_TITLE : B_TITLE,
    ...over,
  };
}
const readyNote = (meetingId: string, markdown: string) => note({
  meetingId, state: 'ready', markdown, titles: TITLES,
  projects: ['a', 'broadcom-pnc-bank'], suggestedProject: 'broadcom-pnc-bank',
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
async function switchTo(meetingId: string) {
  await act(async () => { renderer.update(<MeetingNoteBar meetingId={meetingId} onFinished={onFinished} />); });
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
const alerts = () => renderer.root.findAllByProps({ role: 'alert' });
const calls = (command: string) => invoke.mock.calls.filter((c) => c[0] === command);

// getNote per meeting: A and B each answer with their own note.
function getByMeeting(a: unknown, b: unknown) {
  handlers.assistant_meeting_note_get = async (args) => (args.meetingId === A ? a : b);
}

beforeEach(() => {
  handlers = {};
  invoke.mockClear();
  listen.mockClear();
  onFinished.mockClear();
  active.clear();
});

describe('example 1: a draft reply that lands after the switch', () => {
  for (const state of ['drafting', 'ready']) {
    test(`A's ${state} reply leaves B's idle bar alone`, async () => {
      getByMeeting(note({ meetingId: A }), note({ meetingId: B }));
      const reply = deferred<unknown>();
      handlers.assistant_meeting_note_draft = () => reply.promise;
      await mount(A);
      await click('Draft note');
      expect(calls('assistant_meeting_note_draft')[0][1]).toEqual({ meetingId: A });
      await switchTo(B);
      expect(text()).toContain('Draft note');
      await act(async () => {
        reply.resolve(state === 'ready'
          ? readyNote(A, '## Summary\n\nDennis note.')
          : note({ meetingId: A, state: 'drafting', markdown: '## Summary\n\nDennis note.' }));
      });
      expect(text()).toContain('Draft note');
      expect(text()).not.toContain('Dennis note.');
      expect(text()).not.toContain('Drafting note...');
      expect(button('Save')).toBeUndefined();
      expect(calls('assistant_meeting_note_save')).toHaveLength(0);
    });
  }
});

describe('example 2: a draft refusal that lands after the switch', () => {
  test('B shows no alert', async () => {
    getByMeeting(note({ meetingId: A }), note({ meetingId: B }));
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_draft = () => reply.promise;
    await mount(A);
    await click('Draft note');
    await switchTo(B);
    await act(async () => { reply.reject('This meeting has no transcript to draft from.'); });
    expect(alerts()).toHaveLength(0);
    expect(text()).not.toContain('no transcript');
    expect(text()).toContain('Draft note');
  });
});

describe('example 3: a Save or Discard rejection that lands after the switch', () => {
  test('a Save rejection for A shows nothing on B', async () => {
    getByMeeting(readyNote(A, '## Summary\n\nDennis note.'), readyNote(B, '## Summary\n\nStorage note.'));
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_save = () => reply.promise;
    await mount(A);
    await click('Save');
    expect(calls('assistant_meeting_note_save')[0][1]).toMatchObject({ meetingId: A });
    await switchTo(B);
    expect(text()).toContain('Storage note.');
    await act(async () => { reply.reject("This meeting's note is already filed."); });
    expect(text()).not.toContain('Could not save the note');
    expect(text()).not.toContain('already filed');
    expect(text()).toContain('Storage note.');
  });

  test('a Discard rejection for A shows nothing on B', async () => {
    getByMeeting(readyNote(A, '## Summary\n\nDennis note.'), readyNote(B, '## Summary\n\nStorage note.'));
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_discard = () => reply.promise;
    await mount(A);
    await click('Discard');
    expect(calls('assistant_meeting_note_discard')[0][1]).toMatchObject({ meetingId: A });
    await switchTo(B);
    await act(async () => { reply.reject("This meeting's note is already filed."); });
    expect(text()).not.toContain('Could not save the note');
    expect(text()).not.toContain('already filed');
    expect(text()).toContain('Storage note.');
  });
});

describe('example 4: no switch, the same bar shows what lands', () => {
  test('a held draft reply shows on the same meeting', async () => {
    getByMeeting(note({ meetingId: A }), note({ meetingId: B }));
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_draft = () => reply.promise;
    await mount(A);
    await click('Draft note');
    expect(text()).toContain('Draft note');
    await act(async () => { reply.resolve(readyNote(A, '## Summary\n\nDennis note.')); });
    expect(text()).toContain('Dennis note.');
    expect(button('Save')).toBeDefined();
  });

  test('a held draft refusal shows as an alert on the same meeting', async () => {
    getByMeeting(note({ meetingId: A }), note({ meetingId: B }));
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_draft = () => reply.promise;
    await mount(A);
    await click('Draft note');
    await act(async () => { reply.reject('This meeting has no transcript to draft from.'); });
    expect(alerts()).toHaveLength(1);
    expect(alerts()[0].children.join('')).toBe('This meeting has no transcript to draft from.');
  });

  test('a held save rejection shows Could not save the note on the same meeting', async () => {
    getByMeeting(readyNote(A, '## Summary\n\nDennis note.'), note({ meetingId: B }));
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_save = () => reply.promise;
    await mount(A);
    await click('Save');
    await act(async () => { reply.reject("This meeting's note is already filed."); });
    expect(text()).toContain("Could not save the note: This meeting's note is already filed.");
    expect(text()).toContain('Dennis note.');
  });

  test('a held discard rejection shows Could not save the note on the same meeting', async () => {
    getByMeeting(readyNote(A, '## Summary\n\nDennis note.'), note({ meetingId: B }));
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_discard = () => reply.promise;
    await mount(A);
    await click('Discard');
    await act(async () => { reply.reject('boom'); });
    expect(text()).toContain('Could not save the note: boom');
  });
});
