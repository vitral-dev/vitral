// The components a generated screen may use: the definitions of src/schemas.ts with their React
// renderers. Every live component checks its `query`, `args` and columns against the catalog when it
// renders and says what is wrong in place; none of them throws.
import { createLibrary, defineComponent, useIsStreaming, useStateField } from "@openuidev/react-lang";
import { useId, useState, type ReactNode } from "react";
import { MAX_ROWS } from "./catalog";
import { Chart } from "./chart";
import { formatCell, formatTotal, points, sum } from "./data";
import { LiveRows, Problem, Skeleton } from "./live";
import { prepareChart, prepareStat, prepareTable, type Prepared, type PreparedTable } from "./prepare";
import * as schema from "./schemas";
import { COMPONENT_GROUPS, ROOT } from "./schemas";

/** Draws what a component prepared: its content when ready, a skeleton while the screen is still streaming in. */
function Ready<T>({ prepared, name, children }: { prepared: Prepared<T>; name: string; children: (value: T) => ReactNode }) {
  const streaming = useIsStreaming();
  if (prepared.kind === "ready") return <>{children(prepared.value)}</>;
  if (streaming) return <Skeleton label={`${name} is being written`} />;
  return <Problem>{prepared.kind === "error" ? `${name}: ${prepared.message}` : `${name} is incomplete: a required argument is missing.`}</Problem>;
}

/** "Deals · stage: lead": what the rows are and, for one request, the arguments that chose them. */
function caption({ query, requests }: PreparedTable): string {
  const args = requests.length === 1 ? Object.entries(requests[0]!.args).map(([name, value]) => `${name}: ${value}`) : [];
  return [query.label, ...args].join(" · ");
}

const Screen = defineComponent({
  ...schema.Screen,
  component: ({ props, renderNode }) => (
    <section className="screen" aria-label={props.title}>
      <h2>{props.title}</h2>
      <div className="screen-body">{renderNode(props.children)}</div>
    </section>
  ),
});

const Text = defineComponent({
  ...schema.Text,
  component: ({ props }) =>
    props.style === "heading" ? <h3>{props.text}</h3> : <p className={props.style === "muted" ? "muted" : undefined}>{props.text}</p>,
});

const Stat = defineComponent({
  ...schema.Stat,
  component: ({ props }) => (
    <Ready prepared={prepareStat(props)} name="Stat">
      {(stat) => (
        <LiveRows query={stat.query} requests={stat.requests}>
          {(rows, capped) => (
            <div className="stat">
              <div className="stat-value">
                {stat.aggregate === "sum" && stat.column ? formatTotal(sum(rows, stat.column.name), stat.column.type) : formatTotal(rows.length, "number")}
                {capped && "+"}
              </div>
              <div className="stat-label">{props.label}</div>
              {capped && <div className="stat-hint muted">capped: read up to the row limit</div>}
            </div>
          )}
        </LiveRows>
      )}
    </Ready>
  ),
});

const LiveTable = defineComponent({
  ...schema.LiveTable,
  component: ({ props }) => (
    <Ready prepared={prepareTable(props)} name="LiveTable">
      {(table) => (
        <LiveRows query={table.query} requests={table.requests}>
          {(rows, capped) =>
            rows.length === 0 ? (
              <p className="muted">No rows.</p>
            ) : (
              <>
                <table>
                  <caption>{capped ? `${caption(table)} (capped: read up to the row limit)` : caption(table)}</caption>
                  <thead>
                    <tr>
                      {table.columns.map((column) => (
                        <th key={column.name} scope="col">
                          {column.label}
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {rows.slice(0, MAX_ROWS).map((row, i) => (
                      <tr key={typeof row.id === "string" ? row.id : i}>
                        {table.columns.map((column) => (
                          <td key={column.name} className={column.type === "number" || column.type === "cents" ? "num" : undefined}>
                            {formatCell(row[column.name], column.type)}
                          </td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                </table>
                {rows.length > MAX_ROWS && <p className="muted">Showing the first {MAX_ROWS} of {rows.length} rows.</p>}
              </>
            )
          }
        </LiveRows>
      )}
    </Ready>
  ),
});

const LiveChart = defineComponent({
  ...schema.LiveChart,
  component: ({ props }) => (
    <Ready prepared={prepareChart(props)} name="LiveChart">
      {(chart) => (
        <LiveRows query={chart.query} requests={chart.requests}>
          {(rows, capped) => {
            const data = points(rows, chart.category, chart.aggregate, chart.column?.name ?? null);
            const unit = chart.aggregate === "sum" && chart.column ? chart.column.type : "number";
            const title = chart.aggregate === "sum" && chart.column ? `${chart.column.label} by ${chart.category.label}` : `${chart.query.label} by ${chart.category.label}`;
            return (
              <figure>
                <figcaption>{title}</figcaption>
                <Chart kind={chart.kind} points={data} title={title} format={(value) => formatTotal(value, unit)} />
                {capped && <p className="muted">Capped: read up to the row limit, so the values may be low.</p>}
              </figure>
            );
          }}
        </LiveRows>
      )}
    </Ready>
  ),
});

/** The options of a filter: text, whatever the model wrote. */
const optionsOf = (options: readonly (string | undefined)[] | undefined): string[] =>
  (options ?? []).filter((option): option is string => typeof option === "string");

/**
 * What a `Select` shows for a variable that is not set. lang-core declares a `$variable` the screen uses
 * but never declares with a `null` default, so an unset variable arrives as `null`; a query given `null`
 * for an argument reads every value, and "All" says so.
 */
const UNSET_LABEL = "All";

const Select = defineComponent({
  ...schema.Select,
  component: ({ props }) => {
    const id = useId();
    const field = useStateField(props.label ?? "", props.value);
    const options = optionsOf(props.options);
    const value = typeof field.value === "string" ? field.value : "";
    // What is shown is what is queried: an unset variable has its own first option, and a value that
    // is not in the list (the screen will say so) is shown as itself, never as the first option.
    const odd = value !== "" && !options.includes(value);
    // A variable that started unset keeps its "All" option for the whole session, so the person can go
    // back to it. The first render sees no value yet (undefined); the first value it gets says how it started.
    const [startedUnset, setStartedUnset] = useState<boolean | null>(null);
    if (startedUnset === null && field.value !== undefined) setStartedUnset(value === "");
    return (
      <div className="filter">
        <label htmlFor={id}>{props.label}</label>{" "}
        <select id={id} value={value} onChange={(event) => field.setValue(event.target.value)}>
          {(value === "" || startedUnset === true) && <option value="">{UNSET_LABEL}</option>}
          {odd && <option value={value}>{value}</option>}
          {options.map((option) => (
            <option key={option} value={option}>
              {option}
            </option>
          ))}
        </select>
      </div>
    );
  },
});

const SegmentedFilter = defineComponent({
  ...schema.SegmentedFilter,
  component: ({ props }) => {
    const field = useStateField(props.label ?? "", props.value);
    return (
      <fieldset className="filter segmented">
        <legend>{props.label}</legend>
        {optionsOf(props.options).map((option) => (
          <button key={option} type="button" aria-pressed={field.value === option} onClick={() => field.setValue(option)}>
            {option}
          </button>
        ))}
      </fieldset>
    );
  },
});

export const library = createLibrary({
  root: ROOT,
  components: [Screen, Text, Stat, LiveTable, LiveChart, Select, SegmentedFilter],
  componentGroups: COMPONENT_GROUPS,
});
