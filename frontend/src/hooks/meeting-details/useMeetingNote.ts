'use client';

import { useCallback, useEffect, useRef, useState } from 'react';
import { meetingAssistantService } from '@/services/meetingAssistantService';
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
  const [note, setNote] = useState<MeetingNote | null>(null);
  const [draftError, setDraftError] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  // A reply for a meeting the page has left is dropped, like getNote's below.
  const shown = useRef(meetingId);
  shown.current = meetingId;
  // Events seen for the shown meeting: a draft reply older than an event is stale.
  const events = useRef(0);

  useEffect(() => {
    let current = true;
    let unlisten: (() => void) | null = null;
    setNote(null);
    setDraftError(null);
    setSaveError(null);
    meetingAssistantService.getNote(meetingId).then(
      (loaded) => { if (current) setNote((now) => now ?? loaded); },
      () => {},
    );
    meetingAssistantService.onNote((next) => {
      if (current && next.meetingId === meetingId) {
        events.current += 1;
        setNote(next);
      }
    }).then((off) => {
      if (current) unlisten = off;
      else off();
    });
    return () => {
      current = false;
      unlisten?.();
    };
  }, [meetingId]);

  const draft = useCallback(async () => {
    setDraftError(null);
    const seen = events.current;
    try {
      const reply = await meetingAssistantService.draftNote(meetingId);
      if (shown.current === meetingId && events.current === seen) setNote(reply);
    } catch (error) {
      if (shown.current === meetingId) setDraftError(String(error));
    }
  }, [meetingId]);

  const save = useCallback(async (project: string | null, title: NoteTitleInput | null) => {
    setSaveError(null);
    try {
      await meetingAssistantService.saveNote(meetingId, project, title);
    } catch (error) {
      if (shown.current === meetingId) setSaveError(String(error));
    }
  }, [meetingId]);

  const discard = useCallback(async (title: NoteTitleInput | null) => {
    setSaveError(null);
    try {
      await meetingAssistantService.discardNote(meetingId, title);
    } catch (error) {
      if (shown.current === meetingId) setSaveError(String(error));
    }
  }, [meetingId]);

  return { note, draftError, saveError, draft, save, discard };
}
