// Bar and line charts as plain SVG: no chart library. The data is a short list of labelled values.
import type { Point } from "./data";

const WIDTH = 480;
const HEIGHT = 240;
const PAD = { left: 64, right: 16, top: 24, bottom: 44 };
const MAX_LABEL = 12;

const short = (label: string) => (label.length > MAX_LABEL ? `${label.slice(0, MAX_LABEL - 1)}…` : label);

export function Chart({
  kind,
  points,
  title,
  format,
}: {
  kind: "bar" | "line";
  points: readonly Point[];
  title: string;
  format: (value: number) => string;
}) {
  if (points.length === 0) return <p className="muted">No data.</p>;
  const plotW = WIDTH - PAD.left - PAD.right;
  const plotH = HEIGHT - PAD.top - PAD.bottom;
  const max = Math.max(...points.map((point) => point.value), 1);
  const band = plotW / points.length;
  const x = (i: number) => PAD.left + band * (i + 0.5);
  const y = (value: number) => PAD.top + plotH - (value / max) * plotH;
  const summary = `${kind === "bar" ? "Bar" : "Line"} chart, ${title}: ${points.map((point) => `${point.label} ${format(point.value)}`).join(", ")}`;

  return (
    <svg className="chart" viewBox={`0 0 ${WIDTH} ${HEIGHT}`} role="img" aria-label={summary}>
      {[0, 0.5, 1].map((fraction) => (
        <g key={fraction}>
          <line className="chart-grid" x1={PAD.left} x2={WIDTH - PAD.right} y1={y(max * fraction)} y2={y(max * fraction)} />
          <text className="chart-axis" x={PAD.left - 6} y={y(max * fraction) + 4} textAnchor="end">
            {format(max * fraction)}
          </text>
        </g>
      ))}
      {kind === "bar"
        ? points.map((point, i) => {
            const barW = Math.min(band * 0.6, 64);
            return (
              <rect key={point.label} className="chart-mark" x={x(i) - barW / 2} y={y(point.value)} width={barW} height={PAD.top + plotH - y(point.value)}>
                <title>{`${point.label}: ${format(point.value)}`}</title>
              </rect>
            );
          })
        : (
          <>
            <polyline className="chart-line" fill="none" points={points.map((point, i) => `${x(i)},${y(point.value)}`).join(" ")} />
            {points.map((point, i) => (
              <circle key={point.label} className="chart-mark" cx={x(i)} cy={y(point.value)} r={4}>
                <title>{`${point.label}: ${format(point.value)}`}</title>
              </circle>
            ))}
          </>
        )}
      {points.map((point, i) => (
        <text key={point.label} className="chart-axis" x={x(i)} y={HEIGHT - PAD.bottom + 18} textAnchor="middle">
          {short(point.label)}
        </text>
      ))}
    </svg>
  );
}
