import { useMemo } from "react";
import type { CapabilitiesContext, Messages } from "@vitral-dev/data-browser/core";
import { DataBrowser, htmlDataBrowserUI, type DataBrowserUI, type HistoryMode } from "@vitral-dev/data-browser/react";
import en from "@vitral-dev/data-browser/messages/en.json";
import { createConsoleDataAdapters, type ConsoleDataAdapters } from "../../../client/data-adapter";
import type { ConsoleModule, ModuleRenderContext } from "../../../registry";
import { useConsoleRuntime } from "../../shell/runtime";

/**
 * The operator holds the admin token, so the console allows edits; the
 * engine still decides (`VITRAL_DATA_BROWSER_WRITES`, protected tables).
 */
const OPERATOR_CAPABILITIES: CapabilitiesContext = { userCanWrite: true, editingEnabled: true };

export interface DataBrowserPageOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  engineBase?: string;
  /** Replace the proxy adapters (tests, or a host with its own transport). */
  adapters?: ConsoleDataAdapters;
  /** UI slots. Default: the package's plain HTML slots, themed by CSS variables. */
  ui?: DataBrowserUI;
  messages?: Messages;
  locale?: string;
  /** Scopes remembered column widths. */
  deploymentId?: string;
}

export interface DataBrowserPageProps extends DataBrowserPageOptions {
  context: ModuleRenderContext;
}

export function DataBrowserPage({ context, engineBase, adapters, ui, messages, locale, deploymentId }: DataBrowserPageProps) {
  const runtime = useConsoleRuntime();
  const resolved = useMemo(
    () => adapters ?? createConsoleDataAdapters({ base: engineBase, onUnauthorized: () => runtime.onUnauthorized() }),
    [adapters, engineBase, runtime],
  );
  const { pathname, navigate } = context;
  return (
    <div className="vc-page vc-page-data">
      <DataBrowser
        adapter={resolved.adapter}
        writeAdapter={resolved.writeAdapter}
        writeEnvironment="oss"
        capabilitiesContext={OPERATOR_CAPABILITIES}
        ui={ui ?? htmlDataBrowserUI}
        messages={messages ?? en}
        locale={locale ?? "en"}
        deploymentId={deploymentId ?? "self-host"}
        url={context.search}
        onUrlChange={(params: URLSearchParams, history: HistoryMode) => {
          const query = params.toString();
          navigate(`${pathname}${query ? `?${query}` : ""}`, { replace: history !== "push" });
        }}
      />
    </div>
  );
}

/** The `data-browser` capability, mounted at `/data`. */
export function dataBrowserModule(options: DataBrowserPageOptions = {}): ConsoleModule {
  return {
    id: "data-browser",
    title: "Data browser",
    path: "/data",
    render: (context) => <DataBrowserPage context={context} {...options} />,
  };
}
