import { useEffect, useState } from 'react';

/** A form's private copy of a saved value: edits stay here until saved, a new saved value replaces them. */
export function useDraft<T>(saved: T) {
  const [draft, setDraft] = useState(saved);
  useEffect(() => setDraft(saved), [saved]);
  return [draft, setDraft] as const;
}
