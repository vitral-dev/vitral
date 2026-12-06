import { useMutation, useQuery, useVitralAuth } from "@vitral-dev/client/react";
import { Component, useEffect, useState, type FormEvent, type ReactNode } from "react";
import { api } from "./api";
import { client, tenantId, url } from "./client";

/** `useQuery` throws when the engine refuses the query (for example: not a member of the tenant). */
class QueryErrorBoundary extends Component<{ children: ReactNode }, { error: Error | null }> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  render() {
    if (this.state.error === null) return this.props.children;
    return (
      <p role="alert">
        The engine refused the query: {this.state.error.message}.{" "}
        <button onClick={() => this.setState({ error: null })}>Try again</button>
      </p>
    );
  }
}

function Notes() {
  // A live query: `undefined` while loading, then the full result again after every commit that
  // touches it, whoever made it.
  const notes = useQuery(api.listNotes, { tenantId });
  const addNote = useMutation(api.addNote);
  const [text, setText] = useState("");
  const [failure, setFailure] = useState<string | null>(null);

  async function submit(event: FormEvent) {
    event.preventDefault();
    const trimmed = text.trim();
    if (trimmed === "") return;
    setFailure(null);
    try {
      await addNote({ tenantId, text: trimmed });
      setText("");
    } catch (error) {
      setFailure(error instanceof Error ? error.message : String(error));
    }
  }

  return (
    <>
      <form onSubmit={submit}>
        <input value={text} onChange={(e) => setText(e.target.value)} placeholder="A note" aria-label="A note" />{" "}
        <button type="submit">Add</button>
      </form>
      {failure !== null && <p role="alert">Could not add the note: {failure}</p>}
      {notes === undefined ? (
        <p>Loading…</p>
      ) : notes.length === 0 ? (
        <p>No notes yet.</p>
      ) : (
        <ul>
          {[...notes]
            .sort((a, b) => b.at - a.at)
            .map((note) => (
              <li key={note.id}>
                {note.text} <small>{new Date(note.at).toLocaleString()}</small>
              </li>
            ))}
        </ul>
      )}
    </>
  );
}

export function App() {
  const { isLoading, isAuthenticated } = useVitralAuth();
  const [authError, setAuthError] = useState<string | null>(null);
  useEffect(() => client.onAuthError(setAuthError), []);
  useEffect(() => {
    if (isAuthenticated) setAuthError(null);
  }, [isAuthenticated]);

  return (
    <main style={{ fontFamily: "system-ui, sans-serif", maxWidth: 32 * 16, margin: "2rem auto" }}>
      <h1>Notes</h1>
      <p>
        <small>
          Tenant <code>{tenantId}</code> on <code>{url}</code>
        </small>
      </p>
      {authError !== null && <p role="alert">Sign-in failed: {authError}</p>}
      {isLoading ? (
        <p>Signing in…</p>
      ) : !isAuthenticated ? (
        <p>
          Not signed in. For development, set <code>VITE_VITRAL_DEV_TOKEN</code> in <code>.env.local</code> and restart{" "}
          <code>npm run dev</code> (see README.md).
        </p>
      ) : (
        <QueryErrorBoundary>
          <Notes />
        </QueryErrorBoundary>
      )}
    </main>
  );
}
