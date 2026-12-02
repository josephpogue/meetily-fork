'use client';

import type { MeetingNote } from '@/types';
import type { NoteTitleInput } from '@/services/assistantService';

export interface UseMeetingNote {
  /** The page note as the backend last reported it; null until the first get lands. */
  note: MeetingNote | null;
  /** A Draft note refusal ("This meeting has no transcript to draft from.") until the next draft; null otherwise. */
  draftError: string | null;
  /** The last Save refusal or failure text until the next Save or Discard; null otherwise. */
  saveError: string | null;
  draft(): Promise<void>;
  save(project: string | null, title: NoteTitleInput | null): Promise<void>;
  discard(title: NoteTitleInput | null): Promise<void>;
}

/**
 * The page note of meeting `meetingId`: loads it with getNote on mount and on
 * a new id, follows "assistant-meeting-note" events for that id only, and
 * never changes `note` on its own (only a getNote, draftNote reply or event does).
 */
export function useMeetingNote(meetingId: string): UseMeetingNote {
  void meetingId;
  throw new Error('not implemented');
}
