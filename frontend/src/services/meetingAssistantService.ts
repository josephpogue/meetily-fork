import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import type { MeetingAssistantItem, MeetingAssistantMeta, MeetingNote } from '@/types';
import type { NoteTitleInput, SavedNote } from '@/services/assistantService';

/** The assistant items saved for past meetings (Rust: api_*_meeting_assistant). */
export const meetingAssistantService = {
  /** The meeting's saved items in call-time order; empty when none were saved. */
  getItems(meetingId: string): Promise<MeetingAssistantItem[]> {
    return invoke<MeetingAssistantItem[]>('api_get_meeting_assistant', { meetingId });
  },

  /** The meeting's brief and where it was filed; empty brief and nulls when there is no record. */
  getMeta(meetingId: string): Promise<MeetingAssistantMeta> {
    return invoke<MeetingAssistantMeta>('api_get_meeting_assistant_meta', { meetingId });
  },

  /** Deletes the saved items with these ids (and rewrites assistant.json and the vault note); resolves with the rows deleted. */
  deleteSelected(meetingId: string, ids: string[]): Promise<number> {
    return invoke<number>('api_delete_meeting_assistant_items', { meetingId, ids });
  },

  /** The meeting's page note as it stands (assistant_meeting_note_get). */
  getNote(meetingId: string): Promise<MeetingNote> {
    return invoke<MeetingNote>('assistant_meeting_note_get', { meetingId });
  },

  /** Draft note (assistant_meeting_note_draft); rejects with the refusal text. */
  draftNote(meetingId: string): Promise<MeetingNote> {
    return invoke<MeetingNote>('assistant_meeting_note_draft', { meetingId });
  },

  /** Save (assistant_meeting_note_save) with { meetingId, project, title, titleEdited }. */
  saveNote(meetingId: string, project: string | null, title: NoteTitleInput | null): Promise<SavedNote> {
    return invoke<SavedNote>('assistant_meeting_note_save', {
      meetingId, project, title: title?.text ?? null, titleEdited: title?.edited ?? false,
    });
  },

  /** Discard (assistant_meeting_note_discard) with { meetingId, title, titleEdited }. */
  discardNote(meetingId: string, title: NoteTitleInput | null): Promise<void> {
    return invoke<void>('assistant_meeting_note_discard', {
      meetingId, title: title?.text ?? null, titleEdited: title?.edited ?? false,
    });
  },

  /** Listens for "assistant-meeting-note" (every meeting's; callers filter by meetingId). */
  onNote(callback: (note: MeetingNote) => void): Promise<UnlistenFn> {
    return listen<MeetingNote>('assistant-meeting-note', (event) => callback(event.payload));
  },
};
