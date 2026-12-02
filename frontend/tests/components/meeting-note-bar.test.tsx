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
// Active "assistant-meeting-note" listeners; an unlisten removes its own.
type Listener = (event: { payload: unknown }) => void;
const active = new Set<Listener>();
const listenedNames: string[] = [];
const unlistenCalls = { count: 0 };
const listen = mock(async (name: string, cb: Listener) => {
  listenedNames.push(name);
  active.add(cb);
  return () => { unlistenCalls.count += 1; active.delete(cb); };
});
let liveState = 'idle';
mock.module('@tauri-apps/api/core', () => ({ invoke }));
mock.module('@tauri-apps/api/event', () => ({ listen }));
mock.module('../../src/contexts/AssistantContext', () => ({
  useAssistant: () => ({ note: { state: liveState, markdown: '', error: null, titles: null } }),
}));
mock.module('../../src/components/Sidebar/SidebarProvider', () => ({
  useSidebar: () => ({ refetchMeetings: async () => {} }),
}));

const { MeetingNoteBar } = await import('../../src/components/MeetingDetails/MeetingNoteBar');
const { useMeetingNote } = await import('../../src/hooks/meeting-details/useMeetingNote');

const TITLES = {
  byProject: { 'broadcom-pnc-bank': 'PNC - Storage Discovery 12/2/26' },
  noProject: 'Storage Discovery 12/2/26',
  current: 'Zoom Meeting',
  keepCurrent: false,
};
function note(over: Record<string, unknown> = {}) {
  return {
    meetingId: 'm1', state: 'idle', markdown: '', error: null, titles: null, projects: [],
    suggestedProject: null, savedProject: null, filed: null, liveMeeting: false, meetingTitle: 'Zoom Meeting',
    ...over,
  };
}
const readyNote = (over: Record<string, unknown> = {}) => note({
  state: 'ready', markdown: '## Summary\n\nWave order.', titles: TITLES,
  projects: ['a', 'b', 'broadcom-pnc-bank'], suggestedProject: 'broadcom-pnc-bank', ...over,
});
function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

let renderer: ReactTestRenderer;
const onFinished = mock((_title: string) => {});
async function mount(meetingId = 'm1') {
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
const calls = (command: string) => invoke.mock.calls.filter((c) => c[0] === command);

beforeEach(() => {
  handlers = {};
  invoke.mockClear();
  listen.mockClear();
  onFinished.mockClear();
  active.clear();
  listenedNames.length = 0;
  unlistenCalls.count = 0;
  liveState = 'idle';
});

describe('MeetingNoteBar: one test per state row', () => {
  test('idle shows Draft note, loaded with getNote for its own meeting', async () => {
    handlers.assistant_meeting_note_get = async () => note();
    await mount();
    expect(calls('assistant_meeting_note_get')[0][1]).toEqual({ meetingId: 'm1' });
    expect(text()).toContain('Draft note');
  });

  test('idle with liveMeeting and a live note drafting or ready shows the notice and no Draft note', async () => {
    handlers.assistant_meeting_note_get = async () => note({ liveMeeting: true });
    for (const state of ['drafting', 'ready']) {
      liveState = state;
      await mount();
      expect(text()).toContain("This meeting's note is open in the note bar.");
      expect(button('Draft note')).toBeUndefined();
    }
  });

  test('idle with liveMeeting and a live note idle, saved or failed still shows Draft note', async () => {
    handlers.assistant_meeting_note_get = async () => note({ liveMeeting: true });
    for (const state of ['idle', 'saved', 'failed']) {
      liveState = state;
      await mount();
      expect(text()).toContain('Draft note');
      expect(text()).not.toContain("This meeting's note is open in the note bar.");
    }
  });

  test('idle without liveMeeting ignores a drafting live note', async () => {
    handlers.assistant_meeting_note_get = async () => note({ liveMeeting: false });
    liveState = 'drafting';
    await mount();
    expect(text()).toContain('Draft note');
  });

  test('drafting shows Drafting note... (a remount whose getNote returns drafting)', async () => {
    handlers.assistant_meeting_note_get = async () => note({ state: 'drafting' });
    await mount();
    expect(text()).toContain('Drafting note...');
    await act(async () => { renderer.unmount(); });
    await mount();
    expect(text()).toContain('Drafting note...');
    expect(button('Draft note')).toBeUndefined();
  });

  test('ready shows the preview, title box, project select with the suggestion, and enabled Save', async () => {
    handlers.assistant_meeting_note_get = async () => readyNote();
    await mount();
    expect(text()).toContain('Wave order.');
    expect(renderer.root.findByProps({ 'aria-label': 'Meeting title' }).props.value).toBe('PNC - Storage Discovery 12/2/26');
    expect(select().props.value).toBe('broadcom-pnc-bank');
    expect(select().findAllByType('option').map((o) => collect(o.children)))
      .toEqual(['broadcom-pnc-bank (suggested)', 'No project', 'a', 'b']);
    expect(button('Save')!.props.disabled).toBeFalsy();
  });

  test('failed shows the error and Try again calls draftNote', async () => {
    handlers.assistant_meeting_note_get = async () => note({ state: 'failed', error: 'claude exited 1' });
    handlers.assistant_meeting_note_draft = async () => note({ state: 'drafting' });
    await mount();
    expect(text()).toContain('claude exited 1');
    await click('Try again');
    expect(calls('assistant_meeting_note_draft')[0][1]).toEqual({ meetingId: 'm1' });
  });

  test('saved names the project from the payload, or says no project', async () => {
    handlers.assistant_meeting_note_get = async () => note({ state: 'saved', savedProject: 'broadcom-pnc-bank' });
    await mount();
    expect(text()).toContain('Note saved to broadcom-pnc-bank.');
    await emit(note({ state: 'saved', savedProject: null }));
    expect(text()).toContain('Note saved, no project.');
  });

  test('filed shows the filed line with the project, or no project, and no Draft note', async () => {
    handlers.assistant_meeting_note_get = async () => note({
      state: 'filed', filed: { project: 'broadcom-pnc-bank', notePath: '/v/n.md', filedAt: '2026-12-02T10:00:00Z' },
    });
    await mount();
    expect(text()).toContain('Note filed to the vault under broadcom-pnc-bank.');
    expect(button('Draft note')).toBeUndefined();
    await emit(note({ state: 'filed', filed: { project: null, notePath: '/v/n.md', filedAt: '2026-12-02T10:00:00Z' } }));
    expect(text()).toContain('Note filed to the vault, no project.');
    expect(button('Draft note')).toBeUndefined();
  });
});

describe('MeetingNoteBar: the bar shows only what the owner says', () => {
  test('a click with draftNote pending still shows Draft note; the reply then shows Drafting note...', async () => {
    handlers.assistant_meeting_note_get = async () => note();
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_draft = () => reply.promise;
    await mount();
    await click('Draft note');
    expect(calls('assistant_meeting_note_draft')).toHaveLength(1);
    expect(text()).toContain('Draft note');
    expect(text()).not.toContain('Drafting note...');
    await act(async () => { reply.resolve(note({ state: 'drafting' })); });
    expect(text()).toContain('Drafting note...');
  });

  test('with draftNote pending, an event saying drafting shows Drafting note...', async () => {
    handlers.assistant_meeting_note_get = async () => note();
    handlers.assistant_meeting_note_draft = () => new Promise(() => {});
    await mount();
    await click('Draft note');
    expect(text()).not.toContain('Drafting note...');
    await emit(note({ state: 'drafting' }));
    expect(text()).toContain('Drafting note...');
  });

  test('an event for another meeting changes nothing', async () => {
    handlers.assistant_meeting_note_get = async () => note();
    await mount();
    await emit(readyNote({ meetingId: 'other' }));
    expect(text()).toContain('Draft note');
    expect(text()).not.toContain('Wave order.');
  });

  test('an event for its own meeting changes the bar', async () => {
    handlers.assistant_meeting_note_get = async () => note();
    await mount();
    await emit(readyNote());
    expect(text()).toContain('Wave order.');
  });

  test('a new meetingId prop loads that meeting\'s note', async () => {
    handlers.assistant_meeting_note_get = async (args) =>
      args.meetingId === 'm2' ? note({ meetingId: 'm2', state: 'drafting' }) : note();
    await mount('m1');
    expect(text()).toContain('Draft note');
    await act(async () => { renderer.update(<MeetingNoteBar meetingId="m2" onFinished={onFinished} />); });
    expect(calls('assistant_meeting_note_get').map((c) => c[1])).toContainEqual({ meetingId: 'm2' });
    expect(text()).toContain('Drafting note...');
    await emit(note({ meetingId: 'm1', state: 'saved' }));
    expect(text()).toContain('Drafting note...');
  });

  test('unmounting removes the listener', async () => {
    handlers.assistant_meeting_note_get = async () => note();
    await mount();
    expect(active.size).toBe(1);
    await act(async () => { renderer.unmount(); });
    expect(unlistenCalls.count).toBe(1);
    expect(active.size).toBe(0);
  });

  test('only the page-note command and event are used, never the live assistant-note event', async () => {
    handlers.assistant_meeting_note_get = async () => readyNote();
    handlers.assistant_meeting_note_save = async () => ({ notePath: '/v/n.md', project: 'broadcom-pnc-bank' });
    await mount();
    await click('Save');
    expect(listenedNames.length).toBeGreaterThan(0);
    expect(listenedNames.every((n) => n === 'assistant-meeting-note')).toBe(true);
    expect(invoke.mock.calls.every((c) => String(c[0]).startsWith('assistant_meeting_note_'))).toBe(true);
  });
});

describe('MeetingNoteBar: refusals and save failures', () => {
  test('a draft refusal shows its text as an alert under Draft note, and the next click clears it', async () => {
    handlers.assistant_meeting_note_get = async () => note();
    handlers.assistant_meeting_note_draft = async () => { throw 'This meeting has no transcript to draft from.'; };
    await mount();
    await click('Draft note');
    expect(renderer.root.findByProps({ role: 'alert' }).children.join('')).toBe('This meeting has no transcript to draft from.');
    expect(text()).toContain('Draft note');
    handlers.assistant_meeting_note_draft = () => new Promise(() => {});
    await click('Draft note');
    expect(renderer.root.findAllByProps({ role: 'alert' })).toHaveLength(0);
    expect(text()).not.toContain('no transcript');
  });

  test('a save rejection shows Could not save the note: <text>, keeps the bar ready, and a later Save clears it', async () => {
    handlers.assistant_meeting_note_get = async () => readyNote();
    handlers.assistant_meeting_note_save = async () => { throw '"nope" is not a project in the vault'; };
    await mount();
    await click('Save');
    expect(text()).toContain('Could not save the note: "nope" is not a project in the vault');
    expect(text()).toContain('Wave order.');
    handlers.assistant_meeting_note_save = async () => ({ notePath: '/v/n.md', project: null });
    await click('Save');
    expect(text()).not.toContain('Could not save the note');
  });

  test('a later Discard also clears the save error', async () => {
    handlers.assistant_meeting_note_get = async () => readyNote();
    handlers.assistant_meeting_note_save = async () => { throw 'nope'; };
    handlers.assistant_meeting_note_discard = async () => undefined;
    await mount();
    await click('Save');
    expect(text()).toContain('Could not save the note: nope');
    await click('Discard');
    expect(text()).not.toContain('Could not save the note');
  });
});

describe('MeetingNoteBar: Save and Discard invoke arguments', () => {
  test('Save sends the pick and the Title box text', async () => {
    handlers.assistant_meeting_note_get = async () => readyNote();
    handlers.assistant_meeting_note_save = async () => ({ notePath: '/v/n.md', project: 'broadcom-pnc-bank' });
    await mount();
    await click('Save');
    expect(calls('assistant_meeting_note_save')[0][1]).toEqual({
      meetingId: 'm1', project: 'broadcom-pnc-bank', title: 'PNC - Storage Discovery 12/2/26', titleEdited: false,
    });
  });

  test('Save with a typed title and No project sends them', async () => {
    handlers.assistant_meeting_note_get = async () => readyNote();
    handlers.assistant_meeting_note_save = async () => ({ notePath: '/v/n.md', project: null });
    await mount();
    await act(async () => { select().props.onChange({ target: { value: '' } }); });
    await act(async () => {
      renderer.root.findByProps({ 'aria-label': 'Meeting title' }).props.onChange({ target: { value: 'Mine' } });
    });
    await click('Save');
    expect(calls('assistant_meeting_note_save')[0][1]).toEqual({
      meetingId: 'm1', project: null, title: 'Mine', titleEdited: true,
    });
  });

  test('Discard sends the Title box text', async () => {
    handlers.assistant_meeting_note_get = async () => readyNote();
    handlers.assistant_meeting_note_discard = async () => undefined;
    await mount();
    await click('Discard');
    expect(calls('assistant_meeting_note_discard')[0][1]).toEqual({
      meetingId: 'm1', title: 'PNC - Storage Discovery 12/2/26', titleEdited: false,
    });
  });
});

describe('MeetingNoteBar: onFinished', () => {
  test('ready to saved by event calls onFinished once with that event\'s meetingTitle', async () => {
    handlers.assistant_meeting_note_get = async () => readyNote();
    await mount();
    await emit(note({ state: 'saved', savedProject: 'a', meetingTitle: 'PNC - Storage Discovery 12/2/26' }));
    expect(onFinished).toHaveBeenCalledTimes(1);
    expect(onFinished).toHaveBeenCalledWith('PNC - Storage Discovery 12/2/26');
    await emit(note({ state: 'saved', savedProject: 'a', meetingTitle: 'PNC - Storage Discovery 12/2/26' }));
    expect(onFinished).toHaveBeenCalledTimes(1);
  });

  test('ready to idle (Discard) calls onFinished once with the event\'s meetingTitle', async () => {
    handlers.assistant_meeting_note_get = async () => readyNote();
    await mount();
    await emit(note({ state: 'idle', meetingTitle: 'Storage Discovery 12/2/26' }));
    expect(onFinished).toHaveBeenCalledTimes(1);
    expect(onFinished).toHaveBeenCalledWith('Storage Discovery 12/2/26');
  });

  test('never on drafting, failed, a redraft, a load, or a refusal', async () => {
    handlers.assistant_meeting_note_get = async () => note();
    handlers.assistant_meeting_note_draft = async () => { throw 'This meeting has no transcript to draft from.'; };
    await mount();
    await click('Draft note');
    await emit(note({ state: 'drafting' }));
    await emit(note({ state: 'failed', error: 'boom' }));
    await emit(note({ state: 'drafting' }));
    await emit(readyNote());
    await emit(note({ state: 'drafting' }));
    await emit(note({ state: 'failed', error: 'boom' }));
    expect(onFinished).not.toHaveBeenCalled();
  });

  test('a note loaded already saved does not call onFinished', async () => {
    handlers.assistant_meeting_note_get = async () => note({ state: 'saved' });
    await mount();
    expect(onFinished).not.toHaveBeenCalled();
  });
});

describe('useMeetingNote', () => {
  let probe: { note: unknown; draftError: unknown; saveError: unknown };
  function Probe({ id }: { id: string }) {
    const hook = useMeetingNote(id);
    probe = hook;
    return null;
  }

  test('note is null until the first get lands, then the reply', async () => {
    const reply = deferred<unknown>();
    handlers.assistant_meeting_note_get = () => reply.promise;
    await act(async () => { renderer = create(<Probe id="m1" />); });
    expect(probe.note).toBeNull();
    expect(probe.draftError).toBeNull();
    expect(probe.saveError).toBeNull();
    await act(async () => { reply.resolve(note({ state: 'drafting' })); });
    expect((probe.note as { state: string }).state).toBe('drafting');
  });

  test('a refused draft sets draftError and leaves the note as it was', async () => {
    handlers.assistant_meeting_note_get = async () => note();
    handlers.assistant_meeting_note_draft = async () => { throw 'The claude program was not found.'; };
    await act(async () => { renderer = create(<Probe id="m1" />); });
    const hook = probe as unknown as { draft(): Promise<void> };
    await act(async () => { await hook.draft(); });
    expect(probe.draftError).toBe('The claude program was not found.');
    expect((probe.note as { state: string }).state).toBe('idle');
  });
});
