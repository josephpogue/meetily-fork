import { afterAll, afterEach, beforeEach, describe, expect, mock, spyOn, test } from 'bun:test';
import type { ReactNode } from 'react';
import { act, create, type ReactTestRenderer, type ReactTestInstance } from 'react-test-renderer';

const originalCore = { ...await import('@tauri-apps/api/core') };
const originalDialog = { ...await import('../../src/components/ui/dialog') };
afterAll(() => {
  mock.module('@tauri-apps/api/core', () => originalCore);
  mock.module('../../src/components/ui/dialog', () => originalDialog);
});

mock.module('../../src/components/ui/dialog', () => ({
  Dialog: ({ open, children }: { open: boolean; children: ReactNode }) => (open ? <div>{children}</div> : null),
  DialogContent: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  DialogHeader: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  DialogFooter: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  DialogTitle: ({ children }: { children: ReactNode }) => <h2>{children}</h2>,
  DialogDescription: ({ children }: { children: ReactNode }) => <p>{children}</p>,
}));

const EMPTY_META = { brief: '', vaultProject: null, vaultNotePath: null, filedAt: null };
let storedMeta: unknown = EMPTY_META;
const invoke = mock(async (command: string, _args?: Record<string, unknown>): Promise<unknown> => {
  if (command === 'api_get_meeting_assistant') return [];
  if (command === 'api_get_meeting_assistant_meta') return storedMeta;
  throw new Error(`unexpected ${command}`);
});
mock.module('@tauri-apps/api/core', () => ({ invoke }));

const { AssistantHistoryPanel } = await import('../../src/components/MeetingDetails/AssistantHistoryPanel');

const textOf = (node: ReactTestInstance | string): string =>
  typeof node === 'string' ? node : node.children.map(textOf).join('');
const reads = (command: string) => invoke.mock.calls.filter((c) => c[0] === command).length;

let renderer: ReactTestRenderer;
async function mount(reloadKey?: number) {
  await act(async () => { renderer = create(<AssistantHistoryPanel meetingId="m1" reloadKey={reloadKey} />); });
}
async function rerender(reloadKey?: number) {
  await act(async () => { renderer.update(<AssistantHistoryPanel meetingId="m1" reloadKey={reloadKey} />); });
}

afterEach(() => { mock.restore(); delete (globalThis as { window?: unknown }).window; });
beforeEach(() => {
  (globalThis as { window?: unknown }).window = { addEventListener: () => {}, removeEventListener: () => {} };
  invoke.mockClear();
  storedMeta = EMPTY_META;
  spyOn(console, 'error').mockImplementation(() => {});
});

describe('AssistantHistoryPanel reloadKey', () => {
  test('a new reloadKey fetches the items and the meta again', async () => {
    await mount(0);
    expect(reads('api_get_meeting_assistant')).toBe(1);
    expect(reads('api_get_meeting_assistant_meta')).toBe(1);
    await rerender(1);
    expect(reads('api_get_meeting_assistant')).toBe(2);
    expect(reads('api_get_meeting_assistant_meta')).toBe(2);
    expect(invoke).toHaveBeenCalledWith('api_get_meeting_assistant', { meetingId: 'm1' });
    expect(invoke).toHaveBeenCalledWith('api_get_meeting_assistant_meta', { meetingId: 'm1' });
  });

  test('the same reloadKey does not fetch again', async () => {
    await mount(3);
    await rerender(3);
    await rerender(3);
    expect(reads('api_get_meeting_assistant')).toBe(1);
    expect(reads('api_get_meeting_assistant_meta')).toBe(1);
  });

  test('the Filed line appears after a reload once the meeting was filed', async () => {
    await mount(0);
    expect(textOf(renderer.root)).not.toContain('Filed to the vault');
    storedMeta = {
      brief: '', vaultProject: 'broadcom-pnc-bank', vaultNotePath: '/v/_sources/meetings/2026-12-02-pnc.md',
      filedAt: '2026-12-02T18:00:00Z',
    };
    await rerender(1);
    expect(textOf(renderer.root)).toContain('Filed to the vault under');
    expect(textOf(renderer.root)).toContain('broadcom-pnc-bank');
  });

  test('without a reloadKey the panel loads once', async () => {
    await mount(undefined);
    expect(reads('api_get_meeting_assistant')).toBe(1);
  });
});
