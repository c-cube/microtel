import { ErrorBoundary, type Resource, type ParentProps } from "solid-js";

// Reading a rejected resource throws; this yields undefined instead so a failed
// refresh degrades to an error note rather than unmounting the page.
export const safe = <T,>(r: Resource<T>) => () => (r.error ? undefined : r());

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

export function ErrorNote(props: { error: unknown; retry: () => void }) {
  return (
    <div class="empty err" role="alert">
      request failed: {message(props.error)}{" "}
      <button class="link" onClick={props.retry}>
        retry
      </button>
    </div>
  );
}

export function PageGuard(props: ParentProps) {
  return (
    <ErrorBoundary fallback={(e) => <ErrorNote error={e} retry={() => location.reload()} />}>
      {props.children}
    </ErrorBoundary>
  );
}
