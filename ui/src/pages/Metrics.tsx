import { For, Show, createEffect, createMemo, createResource, createSignal, on, onCleanup } from "solid-js";
import { useSearchParams } from "@solidjs/router";
import Plot from "../plot";
import HeatmapPlot from "../heatmap";
import { PRESETS, REFRESH, DEFAULT_RANGE_MS, TO_PAD_MS, numParam, presetOf, slidWindow, svcsList, stringList } from "../params";
import { ErrorNote, Lazy, safe } from "../resource";
import { fmtCount, heatmap, points, series as fetchSeries } from "../api";

const fmtBytes = (v: number) => {
  if (v >= 1_073_741_824) return `${(v / 1_073_741_824).toFixed(1)} GB`;
  if (v >= 1_048_576) return `${(v / 1_048_576).toFixed(1)} MB`;
  if (v >= 1024) return `${(v / 1024).toFixed(1)} kB`;
  return String(Math.round(v));
};

const formatter = (name: string) => {
  if (/memory|bytes|heap|_allocated\b/i.test(name)) return fmtBytes;
  if (/duration|latency/i.test(name)) return (v: number) => `${v < 10 ? v.toFixed(2) : Math.round(v)} ms`;
  if (/percent|ratio/i.test(name)) return (v: number) => `${v.toFixed(1)}%`;
  return (v: number) => fmtCount(v);
};

// How cumulative counters ("sum" metrics) are plotted, dashboard-wide.
const UNITS = {
  min: { label: "rate/min", perMs: 60_000, suffix: "/min" },
  sec: { label: "rate/s", perMs: 1_000, suffix: "/s" },
  value: { label: "value", perMs: 0, suffix: "" },
};
type Unit = keyof typeof UNITS;
const DEFAULT_UNIT: Unit = "min";
const unitParam = (raw: unknown): Unit => (raw === "sec" || raw === "value" ? raw : DEFAULT_UNIT);

// Cumulative counter -> rate per `perMs` between consecutive non-null points.
// A decrease means the counter reset; that point has no rate.
function toRate(t: number[], y: (number | null)[], perMs: number): (number | null)[] {
  const out: (number | null)[] = new Array(y.length).fill(null);
  let prev = -1;
  for (let i = 0; i < y.length; i++) {
    const v = y[i];
    if (v == null) continue;
    if (prev >= 0) {
      const d = v - (y[prev] as number);
      const dt = (t[i] - t[prev]) / perMs;
      if (d >= 0 && dt > 0) out[i] = d / dt;
    }
    prev = i;
  }
  return out;
}

const MIN_H = 120;
const MAX_H = 900;

// Bottom-right grab handle: drag to change height (px) and column span.
function ResizeHandle(props: { height: number; setHeight: (h: number) => void; setSpan: (n: number) => void }) {
  const onDown = (e: PointerEvent) => {
    const handle = e.currentTarget as HTMLElement;
    const card = handle.parentElement as HTMLElement;
    const grid = card.parentElement as HTMLElement;
    const gap = parseFloat(getComputedStyle(grid).columnGap) || 0;
    const startW = card.getBoundingClientRect().width;
    const startSpan = Number(card.dataset.span ?? 1);
    const unit = (startW + gap) / startSpan;
    const cols = Math.max(1, Math.round((grid.clientWidth + gap) / unit));
    const x0 = e.clientX, y0 = e.clientY, h0 = props.height;
    handle.setPointerCapture(e.pointerId);
    e.preventDefault();
    const move = (ev: PointerEvent) => {
      props.setHeight(Math.min(MAX_H, Math.max(MIN_H, Math.round(h0 + ev.clientY - y0))));
      props.setSpan(Math.min(cols, Math.max(1, Math.round((startW + ev.clientX - x0 + gap) / unit))));
    };
    const up = () => {
      handle.removeEventListener("pointermove", move);
      handle.removeEventListener("pointerup", up);
      handle.removeEventListener("pointercancel", up);
    };
    handle.addEventListener("pointermove", move);
    handle.addEventListener("pointerup", up);
    handle.addEventListener("pointercancel", up);
  };
  return <div class="rz" title="drag to resize" onPointerDown={onDown} />;
}

const isHistogram = (kind: string) => kind === "histogram" || kind === "exponential_histogram";

function HeatmapCard(props: { name: string; from: number; to: number; svcs: string[]; tick: number; fmt: (v: number) => string }) {
  const query = createMemo(() => {
    const q = new URLSearchParams({ name: props.name, from: String(props.from), to: String(props.to) });
    if (props.svcs.length) q.set("svcs", JSON.stringify(props.svcs));
    return q.toString();
  });
  const [heatRes, { refetch }] = createResource(query, (q) => heatmap(q));
  const heat = safe(heatRes);
  createEffect(on(() => props.tick, () => refetch(), { defer: true }));

  const empty = () => !heatRes.loading && !((heat()?.bounds?.length ?? 0) > 0);
  const [height, setHeight] = createSignal(170);
  const [span, setSpan] = createSignal(1);

  return (
    <section class="card mcard" data-span={span()} style={{ "grid-column": `span ${span()}` }}>
      <div class="card-head">
        <span class="card-title">{props.name}</span>
        <span class="card-sub">
          heatmap
          <Show when={heat()?.truncated}> · capped</Show>
        </span>
      </div>
      <Show when={!empty()} fallback={<Show when={heatRes.error} fallback={<Show when={!heatRes.loading}><div class="empty">no histograms in range</div></Show>}><ErrorNote error={heatRes.error} retry={refetch} /></Show>}>
        <HeatmapPlot heat={heat()!} fmt={props.fmt} height={height()} sync="metrics" />
      </Show>
      <ResizeHandle height={height()} setHeight={setHeight} setSpan={setSpan} />
    </section>
  );
}

function MetricCard(props: { name: string; kind: string; unit: Unit; from: number; to: number; svcs: string[]; tick: number }) {
  const fmt = () => formatter(props.name);
  const query = createMemo(() => {
    const q = new URLSearchParams({ name: props.name, from: String(props.from), to: String(props.to) });
    if (props.svcs.length) q.set("svcs", JSON.stringify(props.svcs));
    return q.toString();
  });
  const [ptsRes, { refetch }] = createResource(query, (q) => points(q));
  const pts = safe(ptsRes);
  createEffect(on(() => props.tick, () => refetch(), { defer: true }));

  const seriesLabel = (label: string, service: string) => {
    const dimensions = label.split(" ").filter((attr) => attr && !attr.startsWith("service.name="));
    const name = service && service !== "unknown" ? service : "unknown service";
    return [name, dimensions.join(" ")].filter(Boolean).join(" · ");
  };
  const [height, setHeight] = createSignal(170);
  const [span, setSpan] = createSignal(1);
  const rate = () => (props.kind === "sum" && props.unit !== "value" ? UNITS[props.unit] : undefined);
  // memoized: Plot reads its series many times per render
  const lines = createMemo(() => {
    const r = rate();
    return (pts()?.lines ?? []).map((l) => ({
      label: seriesLabel(l.label, l.service),
      values: r ? toRate(pts()?.t ?? [], l.y, r.perMs) : l.y,
    }));
  });
  const plotFmt = () => {
    const r = rate();
    return r ? (v: number) => `${fmtCount(Number(v.toPrecision(3)))}${r.suffix}` : fmt();
  };
  const empty = () => !ptsRes.loading && !ptsRes.error && lines().every((l) => l.values.every((v) => v == null));

  return (
    <section class="card mcard" data-span={span()} style={{ "grid-column": `span ${span()}` }}>
      <div class="card-head">
        <span class="card-title">{props.name}</span>
        <span class="card-sub">
          {lines().length} series
          <Show when={pts()?.truncated}> · capped</Show>
        </span>
      </div>
      <Show when={!empty()} fallback={<Show when={ptsRes.error} fallback={<Show when={!ptsRes.loading}><div class="empty">no points in range</div></Show>}><ErrorNote error={ptsRes.error} retry={refetch} /></Show>}>
        <Plot t={pts()?.t ?? []} series={lines()} fmt={plotFmt()} height={height()} sync="metrics" />
      </Show>
      <ResizeHandle height={height()} setHeight={setHeight} setSpan={setSpan} />
    </section>
  );
}

export default function Metrics() {
  const [params, setParams] = useSearchParams();

  const fromMs = () => numParam(params.from, Date.now() - DEFAULT_RANGE_MS);
  const toMs = () => numParam(params.to, Date.now() + TO_PAD_MS);
  const svcs = () => svcsList(params.svcs);
  const selectedNames = () => stringList(params.metrics ?? params.names);
  const rf = () => numParam(params.rf, 60_000);

  const [allSeriesRes] = createResource(fetchSeries);
  const allSeries = safe(allSeriesRes);
  const allNames = createMemo(() => [...new Set((allSeries() ?? []).map((s) => s.name))].sort());
  const names = createMemo(() => {
    const selected = selectedNames();
    return selected.length ? allNames().filter((name) => selected.includes(name)) : allNames();
  });
  const kindOf = (name: string) =>
    (allSeries() ?? []).find((s) => s.name === name)?.kind ?? "gauge";
  const services = createMemo(() =>
    [...new Set((allSeries() ?? []).map((s) => s.service).filter((s): s is string => Boolean(s)))].sort(),
  );

  createEffect(() => {
    if (!params.from || !params.to) setParams({ from: fromMs(), to: toMs(), rf: rf() }, { replace: true });
  });

  return <MetricsBody names={names()} allNames={allNames()} services={services()} selectedNames={selectedNames()} fromMs={fromMs()} toMs={toMs()} svcs={svcs()} rf={rf()} unit={unitParam(params.unit)} kindOf={kindOf} setParams={setParams} />;
}

function MetricsBody(props: {
  names: string[];
  allNames: string[];
  services: string[];
  selectedNames: string[];
  fromMs: number;
  toMs: number;
  svcs: string[];
  rf: number;
  unit: Unit;
  kindOf: (name: string) => string;
  setParams: ReturnType<typeof useSearchParams>[1];
}) {
  const [tick, setTick] = createSignal(0);
  createEffect(
    on(
      () => props.rf,
      (m) => {
        if (!m) return;
        const id = setInterval(() => {
          const w = slidWindow(props.fromMs, props.toMs, m);
          if (w) props.setParams(w, { replace: true });
          else setTick((n) => n + 1);
        }, m);
        onCleanup(() => clearInterval(id));
      },
    ),
  );
  const activePreset = () => presetOf(props.fromMs, props.toMs);
  const setRange = (ms: number) =>
    props.setParams({ from: Date.now() - ms, to: Date.now() + TO_PAD_MS }, { replace: true });
  const addName = (name: string) => {
    if (name) props.setParams({ metrics: JSON.stringify([...new Set([...props.selectedNames, name])]), names: undefined }, { replace: true });
  };
  const removeName = (name: string) => {
    const next = props.selectedNames.filter((item) => item !== name);
    props.setParams({ metrics: next.length ? JSON.stringify(next) : undefined, names: undefined }, { replace: true });
  };
  const addService = (service: string) => {
    if (service) props.setParams({ svcs: JSON.stringify([...new Set([...props.svcs, service])]) }, { replace: true });
  };
  const removeService = (service: string) => {
    const next = props.svcs.filter((item) => item !== service);
    props.setParams({ svcs: next.length ? JSON.stringify(next) : undefined }, { replace: true });
  };
  const clearFilters = () => props.setParams({ metrics: undefined, svcs: undefined }, { replace: true });
  const filtered = () => props.selectedNames.length > 0 || props.svcs.length > 0;

  return (
    <div>
      <div class="toolbar">
        <div class="seg">
          <For each={PRESETS}>
            {([name, ms]) => (
              <button class={activePreset() === name ? "on" : ""} onClick={() => setRange(ms)}>
                {name}
              </button>
            )}
          </For>
        </div>
        <select
          class="ctl"
          value={props.rf}
          onChange={(e) => props.setParams({ rf: Number(e.currentTarget.value) }, { replace: true })}
        >
          <For each={REFRESH}>{(r) => <option value={r[1]}>refresh {r[0]}</option>}</For>
        </select>
        <select
          class="ctl"
          value={props.unit}
          aria-label="Counter display"
          title="how counters are plotted"
          onChange={(e) => props.setParams({ unit: e.currentTarget.value }, { replace: true })}
        >
          <For each={Object.entries(UNITS)}>{([key, u]) => <option value={key} selected={key === props.unit}>{u.label}</option>}</For>
        </select>
        <span class="lbl">{props.names.length} metrics</span>
        <select class="ctl" value="" aria-label="Add metric filter" onChange={(e) => { addName(e.currentTarget.value); e.currentTarget.value = ""; }}>
          <option value="">filter metric…</option>
          <For each={props.allNames.filter((n) => !props.selectedNames.includes(n))}>{(n) => <option value={n}>{n}</option>}</For>
        </select>
        <select class="ctl" value="" aria-label="Add service filter" onChange={(e) => { addService(e.currentTarget.value); e.currentTarget.value = ""; }}>
          <option value="">filter service…</option>
          <For each={props.services.filter((s) => !props.svcs.includes(s))}>{(s) => <option value={s}>{s}</option>}</For>
        </select>
      </div>
      <div class="chips" aria-label="Active metric filters">
        <For each={props.selectedNames}>{(name) => <span class="chip"><span class="chip-kind">metric</span>{name}<button class="chip-x" aria-label={`Remove ${name} metric filter`} onClick={() => removeName(name)}>×</button></span>}</For>
        <For each={props.svcs}>{(svc) => <span class="chip"><span class="chip-kind">service</span>{svc}<button class="chip-x" aria-label={`Remove ${svc} service filter`} onClick={() => removeService(svc)}>×</button></span>}</For>
        <Show when={filtered()}>
          <button class="chip chip-clear" onClick={clearFilters}>clear filters</button>
        </Show>
      </div>
      <Show when={props.names.length > 0} fallback={<div class="empty">{props.allNames.length ? "no metrics match these filters" : "no metrics ingested yet"}</div>}>
        <div class="mgrid">
          <For each={props.names}>
            {(n) => (
              <Lazy>
                <Show when={!isHistogram(props.kindOf(n))} fallback={<HeatmapCard name={n} from={props.fromMs} to={props.toMs} svcs={props.svcs} tick={tick()} fmt={formatter(n)} />}><MetricCard name={n} kind={props.kindOf(n)} unit={props.unit} from={props.fromMs} to={props.toMs} svcs={props.svcs} tick={tick()} /></Show>
              </Lazy>
            )}
          </For>
        </div>
      </Show>
    </div>
  );
}
