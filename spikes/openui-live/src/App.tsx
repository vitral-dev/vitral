import { useVitralAuth } from "@vitral-dev/client/react";
import { Renderer, type OpenUIError } from "@openuidev/react-lang";
import { useEffect, useRef, useState, type FormEvent } from "react";
import { client, fake, generate as defaultGenerate } from "./client";
import { mode, tenantId, url } from "./config";
import { SAMPLE_REQUESTS } from "./fixtures/canned-screens";
import type { Generate } from "./llm";
import { library } from "./library";
import { TenantProvider } from "./live";

/** How often fixture mode changes the data by itself. */
const FIXTURE_CHANGE_MS = 4000;

function useFixtureRunning(): boolean {
  const [running, setRunning] = useState(fake?.running ?? false);
  useEffect(() => {
    const data = fake;
    if (!data) return;
    const stop = data.onRunningChange(setRunning);
    data.start(FIXTURE_CHANGE_MS);
    return () => {
      stop();
      data.pause();
    };
  }, []);
  return running;
}

/** `generate` is a seam for tests; the page passes nothing and gets the one for its mode (src/client.ts). */
export function App({ generate = defaultGenerate }: { generate?: Generate } = {}) {
  const { isLoading, isAuthenticated } = useVitralAuth();
  const [authError, setAuthError] = useState<string | null>(null);
  useEffect(() => client.onAuthError(setAuthError), []);
  useEffect(() => {
    if (isAuthenticated) setAuthError(null);
  }, [isAuthenticated]);

  const running = useFixtureRunning();
  const data = fake;
  const [request, setRequest] = useState(SAMPLE_REQUESTS[0]!);
  const [source, setSource] = useState("");
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);
  const [stopped, setStopped] = useState(false);
  const [errors, setErrors] = useState<OpenUIError[]>([]);
  const controller = useRef<AbortController | null>(null);

  async function run(text: string) {
    const trimmed = text.trim();
    if (trimmed === "") return;
    controller.current?.abort();
    const mine = new AbortController();
    controller.current = mine;
    setRequest(text);
    setSource("");
    setFailure(null);
    setStopped(false);
    setBusy(true);
    let written = "";
    try {
      await generate(trimmed, {
        signal: mine.signal,
        onText: (piece) => {
          written += piece;
          setSource(written);
        },
      });
    } catch (error) {
      // A run that a newer one replaced says nothing. One that stopped for any other reason, the
      // Stop button included, leaves what arrived on screen, marked incomplete.
      if (controller.current === mine) {
        if (mine.signal.aborted) setStopped(true);
        setFailure(mine.signal.aborted ? "You stopped it." : error instanceof Error ? error.message : String(error));
      }
    } finally {
      if (controller.current === mine) {
        controller.current = null;
        setBusy(false);
      }
    }
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    void run(request);
  }

  return (
    <main>
      <header>
        <h1>Generated screens on live queries</h1>
        <p className="muted">
          Mode <strong>{mode}</strong>
          {mode === "live" ? (
            <>
              : tenant <code>{tenantId}</code> on <code>{url}</code>, screens written by the model behind <code>/api/generate</code>.
            </>
          ) : (
            <>: no engine and no model; the data is made up and changes by itself.</>
          )}
        </p>
        {data && (
          <button type="button" onClick={() => (running ? data.pause() : data.start(FIXTURE_CHANGE_MS))}>
            {running ? "Pause the data changes" : "Resume the data changes"}
          </button>
        )}
      </header>
      {authError !== null && <p role="alert">Sign-in failed: {authError}</p>}
      <div className="layout">
        <div className="controls">
          <form onSubmit={submit}>
            <label htmlFor="request">What do you want to see?</label>
            <textarea id="request" rows={3} maxLength={1000} value={request} onChange={(event) => setRequest(event.target.value)} />
            <button type="submit" disabled={busy || request.trim() === ""}>
              Generate
            </button>{" "}
            {busy && (
              <button type="button" onClick={() => controller.current?.abort()}>
                Stop
              </button>
            )}
          </form>
          <p className="muted">Samples:</p>
          <ul className="samples">
            {SAMPLE_REQUESTS.map((sample) => (
              <li key={sample}>
                <button type="button" onClick={() => void run(sample)} disabled={busy}>
                  {sample}
                </button>
              </li>
            ))}
          </ul>
          {failure !== null && source === "" && (stopped ? <p role="status">Stopped.</p> : <p role="alert">Could not generate the screen: {failure}</p>)}
          <details>
            <summary>Source (what the model wrote)</summary>
            <pre aria-live="off">{source === "" ? "Nothing yet." : source}</pre>
          </details>
          {!busy && failure === null && errors.length > 0 && (
            <div role="alert">
              <p>The screen has problems:</p>
              <ul>
                {errors.map((error, i) => (
                  <li key={i}>
                    <code>{error.code}</code>
                    {error.statementId ? <> in <code>{error.statementId}</code></> : null}: {error.message}
                    {error.hint ? ` (${error.hint})` : ""}
                  </li>
                ))}
              </ul>
            </div>
          )}
        </div>
        <div className="screen-pane" aria-busy={busy}>
          {failure !== null && source !== "" && (
            <p role="alert">
              This screen is incomplete: {failure} What is shown is only what arrived before that, and parts of it may be missing or wrong.
            </p>
          )}
          {isLoading ? (
            <p>Signing in…</p>
          ) : !isAuthenticated ? (
            <p>
              Not signed in. For development, set <code>VITE_VITRAL_DEV_TOKEN</code> in <code>.env.local</code> and restart{" "}
              <code>bun run dev</code> (see README.md).
            </p>
          ) : (
            <TenantProvider tenantId={tenantId}>
              <Renderer library={library} response={source === "" ? null : source} isStreaming={busy} onError={setErrors} />
            </TenantProvider>
          )}
        </div>
      </div>
    </main>
  );
}
