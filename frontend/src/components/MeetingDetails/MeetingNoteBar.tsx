'use client';

import { useEffect, useRef } from 'react';
import { Check } from 'lucide-react';
import { NoteBarView } from '@/components/AssistantPanel/NoteBar';
import { useAssistant } from '@/contexts/AssistantContext';
import { useMeetingNote } from '@/hooks/meeting-details/useMeetingNote';

export interface MeetingNoteBarProps {
  meetingId: string;
  /**
   * Called once when the note leaves ready for saved, or for idle after a
   * Discard, with the meeting's name as the backend reports it then.
   */
  onFinished?: (meetingTitle: string) => void;
}

/**
 * Draft note on a saved meeting's page: the end-of-call note bar's look
 * (NoteBarView) driven by useMeetingNote. Shows the filed line instead of
 * Draft note for a filed meeting, and a notice instead of Draft note while
 * this is the call that just ended and its live note is drafting or ready.
 */
export function MeetingNoteBar({ meetingId, onFinished }: MeetingNoteBarProps) {
  const { note, draftError, saveError, draft, save, discard } = useMeetingNote(meetingId);
  const live = useAssistant().note.state;

  // Finished = the note leaves ready for saved, or for idle after a Discard.
  const previous = useRef<string | null>(null);
  useEffect(() => {
    const was = previous.current;
    previous.current = note?.state ?? null;
    if (note && was === 'ready' && (note.state === 'saved' || note.state === 'idle')) {
      onFinished?.(note.meetingTitle);
    }
  }, [note, onFinished]);

  if (!note) return null;

  if (note.state === 'filed') {
    const project = note.filed?.project;
    return (
      <div className="border-t border-gray-200 bg-gray-50 p-3">
        <p role="status" className="flex items-center justify-center gap-1.5 text-sm text-green-700">
          <Check className="h-4 w-4" />
          {project ? (
            <span>
              Note filed to the vault under <b className="font-semibold">{project}</b>.
            </span>
          ) : (
            <span>Note filed to the vault, no project.</span>
          )}
        </p>
      </div>
    );
  }

  if (note.state === 'idle' && note.liveMeeting && (live === 'drafting' || live === 'ready')) {
    return (
      <div className="border-t border-gray-200 bg-gray-50 p-3">
        <p className="text-center text-sm text-gray-500">This meeting's note is open in the note bar.</p>
      </div>
    );
  }

  return (
    <div>
      <NoteBarView
        state={note.state}
        markdown={note.markdown}
        error={note.error}
        titles={note.titles}
        projects={note.projects}
        loaded={note.state === 'ready'}
        suggested={note.suggestedProject}
        saveError={saveError}
        savedProject={note.savedProject}
        onDraft={draft}
        onSave={save}
        onDiscard={discard}
      />
      {draftError && note.state === 'idle' && (
        <p role="alert" className="border-t border-gray-200 bg-gray-50 px-3 pb-3 text-sm text-red-600">{draftError}</p>
      )}
    </div>
  );
}
