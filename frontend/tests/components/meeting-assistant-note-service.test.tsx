import { afterAll, beforeEach, describe, expect, mock, test } from 'bun:test';

const originalCore = { ...await import('@tauri-apps/api/core') };
const originalEvent = { ...await import('@tauri-apps/api/event') };
afterAll(() => {
  mock.module('@tauri-apps/api/core', () => originalCore);
  mock.module('@tauri-apps/api/event', () => originalEvent);
});

const invoke = mock(async (_command: string, _args?: Record<string, unknown>): Promise<unknown> => undefined);
const unlisten = mock(() => {});
let handler: ((event: { payload: unknown }) => void) | undefined;
const listen = mock(async (_name: string, cb: (event: { payload: unknown }) => void) => {
  handler = cb;
  return unlisten;
});
mock.module('@tauri-apps/api/core', () => ({ invoke }));
mock.module('@tauri-apps/api/event', () => ({ listen }));

const { meetingAssistantService } = await import('../../src/services/meetingAssistantService');

beforeEach(() => {
  invoke.mockClear();
  invoke.mockImplementation(async () => undefined);
  listen.mockClear();
  handler = undefined;
});

describe('meetingAssistantService page note functions', () => {
  test('getNote invokes assistant_meeting_note_get with the meeting id and returns the reply', async () => {
    const note = { meetingId: 'm1', state: 'idle' };
    invoke.mockImplementation(async () => note);
    expect(await meetingAssistantService.getNote('m1')).toBe(note as never);
    expect(invoke).toHaveBeenCalledWith('assistant_meeting_note_get', { meetingId: 'm1' });
  });

  test('draftNote invokes assistant_meeting_note_draft with the meeting id', async () => {
    const note = { meetingId: 'm1', state: 'drafting' };
    invoke.mockImplementation(async () => note);
    expect(await meetingAssistantService.draftNote('m1')).toBe(note as never);
    expect(invoke).toHaveBeenCalledWith('assistant_meeting_note_draft', { meetingId: 'm1' });
  });

  test('draftNote rejects with the refusal text as a string', async () => {
    invoke.mockImplementation(async () => { throw 'This meeting has no transcript to draft from.'; });
    let caught: unknown;
    try { await meetingAssistantService.draftNote('m1'); } catch (e) { caught = e; }
    expect(caught).toBe('This meeting has no transcript to draft from.');
  });

  test('saveNote sends project, the title text and titleEdited', async () => {
    invoke.mockImplementation(async () => ({ notePath: '/v/n.md', project: 'a' }));
    const saved = await meetingAssistantService.saveNote('m1', 'a', { text: 'PNC - Call 12/2/26', edited: true });
    expect(saved).toEqual({ notePath: '/v/n.md', project: 'a' });
    expect(invoke).toHaveBeenCalledWith('assistant_meeting_note_save', {
      meetingId: 'm1', project: 'a', title: 'PNC - Call 12/2/26', titleEdited: true,
    });
  });

  test('saveNote with no title and no project sends nulls and titleEdited false', async () => {
    await meetingAssistantService.saveNote('m1', null, null);
    expect(invoke).toHaveBeenCalledWith('assistant_meeting_note_save', {
      meetingId: 'm1', project: null, title: null, titleEdited: false,
    });
  });

  test('saveNote rejects with the backend text', async () => {
    invoke.mockImplementation(async () => { throw '"nope" is not a project in the vault'; });
    let caught: unknown;
    try { await meetingAssistantService.saveNote('m1', 'nope', null); } catch (e) { caught = e; }
    expect(caught).toBe('"nope" is not a project in the vault');
  });

  test('discardNote sends the title text and titleEdited', async () => {
    await meetingAssistantService.discardNote('m1', { text: 'Storage Discovery 12/2/26', edited: false });
    expect(invoke).toHaveBeenCalledWith('assistant_meeting_note_discard', {
      meetingId: 'm1', title: 'Storage Discovery 12/2/26', titleEdited: false,
    });
  });

  test('discardNote with no title sends null and titleEdited false', async () => {
    await meetingAssistantService.discardNote('m1', null);
    expect(invoke).toHaveBeenCalledWith('assistant_meeting_note_discard', {
      meetingId: 'm1', title: null, titleEdited: false,
    });
  });

  test('onNote listens to assistant-meeting-note, passes event.payload and returns the unlisten function', async () => {
    const cb = mock((_note: unknown) => {});
    const off = await meetingAssistantService.onNote(cb as never);
    expect(listen.mock.calls[0][0]).toBe('assistant-meeting-note');
    const payload = { meetingId: 'm1', state: 'ready' };
    handler!({ payload });
    expect(cb).toHaveBeenCalledTimes(1);
    expect(cb.mock.calls[0][0]).toBe(payload);
    off();
    expect(unlisten).toHaveBeenCalled();
  });
});
