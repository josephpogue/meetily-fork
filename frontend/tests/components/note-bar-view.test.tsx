import { afterAll, beforeEach, describe, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const originalSidebar = { ...await import('../../src/components/Sidebar/SidebarProvider') };
afterAll(() => {
  mock.module('../../src/components/Sidebar/SidebarProvider', () => originalSidebar);
});
mock.module('../../src/components/Sidebar/SidebarProvider', () => ({
  useSidebar: () => ({ refetchMeetings: async () => {} }),
}));

const { NoteBarView } = await import('../../src/components/AssistantPanel/NoteBar');
type Props = Parameters<typeof NoteBarView>[0];

const TITLES = {
  byProject: { 'broadcom-pnc-bank': 'PNC - Storage Discovery 12/2/26' },
  noProject: 'Storage Discovery 12/2/26',
  current: 'Zoom Meeting',
  keepCurrent: false,
};

const onDraft = mock(() => {});
const onSave = mock((_project: string | null, _title: unknown) => {});
const onDiscard = mock((_title: unknown) => {});

function base(over: Partial<Props> = {}): Props {
  return {
    state: 'ready', markdown: '## Summary\n\nWave order.', error: null, titles: null,
    projects: ['a', 'b', 'broadcom-pnc-bank'], loaded: true, suggested: 'broadcom-pnc-bank',
    saveError: null, savedProject: undefined, onDraft, onSave, onDiscard, ...over,
  };
}

let renderer: ReactTestRenderer;
async function show(props: Props) {
  await act(async () => { renderer = create(<NoteBarView {...props} />); });
}
async function update(props: Props) {
  await act(async () => { renderer.update(<NoteBarView {...props} />); });
}
function collect(node: unknown): string {
  if (node === null || node === undefined) return '';
  if (typeof node === 'string') return node;
  if (Array.isArray(node)) return node.map(collect).join('');
  return collect((node as { children: unknown[] | null }).children);
}
const text = () => collect(renderer.toJSON());
const select = () => renderer.root.findByProps({ 'aria-label': 'Vault project' });
const titleBox = () => renderer.root.findByProps({ 'aria-label': 'Meeting title' });
const optionLabels = () => select().findAllByType('option').map((o) => collect(o.children));
const button = (label: string) => renderer.root.findAllByType('button').find((b) => collect(b.children) === label)!;
const pick = (value: string) => act(async () => { select().props.onChange({ target: { value } }); });
const type = (value: string) => act(async () => { titleBox().props.onChange({ target: { value } }); });

beforeEach(() => {
  onDraft.mockClear();
  onSave.mockClear();
  onDiscard.mockClear();
});

describe('NoteBarView states', () => {
  test('idle shows Draft note and the click calls onDraft', async () => {
    await show(base({ state: 'idle' }));
    expect(text()).toContain('Draft note');
    await act(async () => { button('Draft note').props.onClick(); });
    expect(onDraft).toHaveBeenCalledTimes(1);
  });

  test('drafting shows Drafting note... and no button', async () => {
    await show(base({ state: 'drafting' }));
    expect(text()).toContain('Drafting note...');
    expect(renderer.root.findAllByType('button')).toHaveLength(0);
  });

  test('failed shows the error, and Try again calls onDraft', async () => {
    await show(base({ state: 'failed', error: 'claude exited 1' }));
    expect(text()).toContain('claude exited 1');
    await act(async () => { button('Try again').props.onClick(); });
    expect(onDraft).toHaveBeenCalledTimes(1);
  });

  test('failed with no error shows Note drafting failed.', async () => {
    await show(base({ state: 'failed', error: null }));
    expect(text()).toContain('Note drafting failed.');
  });

  test('saved names the project, or says no project, or just Note saved.', async () => {
    await show(base({ state: 'saved', savedProject: 'broadcom-pnc-bank' }));
    expect(text()).toContain('Note saved to broadcom-pnc-bank.');
    await update(base({ state: 'saved', savedProject: null }));
    expect(text()).toContain('Note saved, no project.');
    await update(base({ state: 'saved', savedProject: undefined }));
    expect(text()).toContain('Note saved.');
    expect(text()).not.toContain('no project');
  });
});

describe('NoteBarView ready', () => {
  test('shows the preview text, the project select and Save and Discard', async () => {
    await show(base());
    expect(text()).toContain('Wave order.');
    expect(text()).toContain('Project');
    expect(text()).toContain('Save');
    expect(text()).toContain('Discard');
  });

  test('options: Suggested first, then No project, then All projects', async () => {
    await show(base());
    expect(select().props.value).toBe('broadcom-pnc-bank');
    expect(optionLabels()).toEqual(['broadcom-pnc-bank (suggested)', 'No project', 'a', 'b']);
    expect(renderer.root.findAllByType('optgroup').map((g) => g.props.label)).toEqual(['Suggested', 'All projects']);
  });

  test('no Title box without titles', async () => {
    await show(base({ titles: null }));
    expect(renderer.root.findAllByProps({ 'aria-label': 'Meeting title' })).toHaveLength(0);
  });

  test('Save is disabled until loaded', async () => {
    await show(base({ loaded: false, suggested: null, projects: [] }));
    expect(button('Save').props.disabled).toBe(true);
    await update(base({ loaded: true }));
    expect(button('Save').props.disabled).toBeFalsy();
  });

  test('the choice starts at the suggestion once loaded', async () => {
    await show(base({ loaded: false, suggested: null, projects: [] }));
    expect(select().props.value).toBe('');
    await update(base({ loaded: true, suggested: 'b', projects: ['a', 'b'] }));
    expect(select().props.value).toBe('b');
  });

  test('saveError shows Could not save the note: <text>', async () => {
    await show(base({ saveError: 'disk full' }));
    expect(text()).toContain('Could not save the note: disk full');
    await update(base({ saveError: null }));
    expect(text()).not.toContain('Could not save the note');
  });
});

describe('NoteBarView Save and Discard arguments', () => {
  test('Save passes the suggested slug and null title with no titles', async () => {
    await show(base());
    await act(async () => { button('Save').props.onClick(); });
    expect(onSave).toHaveBeenCalledWith('broadcom-pnc-bank', null);
  });

  test('Save with No project passes null', async () => {
    await show(base());
    await pick('');
    await act(async () => { button('Save').props.onClick(); });
    expect(onSave).toHaveBeenCalledWith(null, null);
  });

  test('Discard passes the title input, null with no titles', async () => {
    await show(base());
    await act(async () => { button('Discard').props.onClick(); });
    expect(onDiscard).toHaveBeenCalledWith(null);
  });

  test('with titles Save and Discard pass { text, edited: false } for the suggestion', async () => {
    await show(base({ titles: TITLES }));
    await act(async () => { button('Save').props.onClick(); });
    expect(onSave).toHaveBeenCalledWith('broadcom-pnc-bank', { text: 'PNC - Storage Discovery 12/2/26', edited: false });
    await act(async () => { button('Discard').props.onClick(); });
    expect(onDiscard).toHaveBeenCalledWith({ text: 'PNC - Storage Discovery 12/2/26', edited: false });
  });
});

describe('NoteBarView Title box', () => {
  test('follows the picked project: project title, then the No project title', async () => {
    await show(base({ titles: TITLES }));
    expect(titleBox().props.value).toBe('PNC - Storage Discovery 12/2/26');
    await pick('');
    expect(titleBox().props.value).toBe('Storage Discovery 12/2/26');
    await pick('a');
    expect(titleBox().props.value).toBe('Storage Discovery 12/2/26');
  });

  test('a typed title sticks over later picks and is sent with edited true', async () => {
    await show(base({ titles: TITLES }));
    await type('My own name');
    await pick('');
    expect(titleBox().props.value).toBe('My own name');
    await act(async () => { button('Save').props.onClick(); });
    expect(onSave).toHaveBeenCalledWith(null, { text: 'My own name', edited: true });
    await act(async () => { button('Discard').props.onClick(); });
    expect(onDiscard).toHaveBeenCalledWith({ text: 'My own name', edited: true });
  });

  test('keepCurrent shows the current name for every pick', async () => {
    const keep = { byProject: {}, noProject: 'Zoom Meeting', current: 'Zoom Meeting', keepCurrent: true };
    await show(base({ titles: keep }));
    expect(titleBox().props.value).toBe('Zoom Meeting');
    await pick('');
    expect(titleBox().props.value).toBe('Zoom Meeting');
  });
});

describe('NoteBarView redraft and reset', () => {
  test('a pick and a typed title survive ready to drafting to ready', async () => {
    await show(base({ titles: TITLES }));
    await pick('b');
    await type('Typed');
    await update(base({ state: 'drafting', titles: TITLES }));
    await update(base({ titles: TITLES }));
    expect(select().props.value).toBe('b');
    expect(titleBox().props.value).toBe('Typed');
    await act(async () => { button('Save').props.onClick(); });
    expect(onSave).toHaveBeenCalledWith('b', { text: 'Typed', edited: true });
  });

  test('going back to idle resets the pick and the typed title', async () => {
    await show(base({ titles: TITLES }));
    await pick('b');
    await type('Typed');
    await update(base({ state: 'idle', titles: TITLES }));
    await update(base({ state: 'drafting', titles: TITLES }));
    await update(base({ titles: TITLES }));
    expect(select().props.value).toBe('broadcom-pnc-bank');
    expect(titleBox().props.value).toBe('PNC - Storage Discovery 12/2/26');
  });
});

describe('NoteBarView hints', () => {
  test('projects null: could not read', async () => {
    await show(base({ projects: null, suggested: null }));
    expect(text()).toContain('Could not read the vault projects. Save keeps the note without a project.');
  });

  test('loaded and empty: no vault projects found', async () => {
    await show(base({ projects: [], suggested: null }));
    expect(text()).toContain('No vault projects found. Save keeps the note without a project.');
    expect(text()).not.toContain('Could not read');
  });

  test('No project', async () => {
    await show(base());
    await pick('');
    expect(text()).toContain('Save keeps the note without a project.');
    expect(text()).not.toContain('Suggested from');
  });

  test('the suggestion', async () => {
    await show(base());
    expect(text()).toContain('Suggested from the brief and the call. Save files the note under this project.');
  });

  test('another project', async () => {
    await show(base());
    await pick('a');
    expect(text()).toContain('Save files the note under this project.');
    expect(text()).not.toContain('Suggested from');
  });
});
