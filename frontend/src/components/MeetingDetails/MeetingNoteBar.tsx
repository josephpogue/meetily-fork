'use client';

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
export function MeetingNoteBar(props: MeetingNoteBarProps): JSX.Element {
  void props;
  throw new Error('not implemented');
}
