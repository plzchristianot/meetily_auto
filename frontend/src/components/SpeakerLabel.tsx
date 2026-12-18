/**
 * Speaker name shown before a transcript line. The user's own (microphone) label is
 * their name or "Yo", so it is identified as anything that is not a remote label.
 */
export function SpeakerLabel({ speaker }: { speaker?: string }) {
  if (!speaker) return null;
  const isRemote = speaker === 'Otros' || /^Hablante \d+$/.test(speaker);

  return (
    <span data-speaker={speaker} className={`mr-2 font-semibold ${isRemote ? 'text-gray-500' : 'text-blue-600'}`}>
      {speaker}
    </span>
  );
}
