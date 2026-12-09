/**
 * The open (self-host) edition: the modules this package registers.
 *
 * Today that is the data browser (home, first in the navigation), logs,
 * env vars, keys, SQL readers, and metrics, plus the "Vitral Cloud" section
 * when `upsell` is on (off by default; the self-host page turns it on). Other open capabilities
 * (`OSS_CAPABILITY_IDS`) are added here as their screens land. Another host
 * builds its console from `ossModules()` plus its own modules:
 *
 *     createConsole({ modules: [...ossModules(), myModule] })
 */

import { createConsole, type ConsoleDefinition, type ConsoleModule } from "./registry";
import { dataBrowserModule, type DataBrowserPageOptions } from "./ui/pages/data-browser";
import { envModule, type EnvPageOptions } from "./ui/pages/env";
import { keysModule, type KeysPageOptions } from "./ui/pages/keys";
import { logsModule, type LogsPageOptions } from "./ui/pages/logs";
import { metricsModule, type MetricsPageOptions } from "./ui/pages/metrics";
import { sqlReadersModule, type SqlReadersPageOptions } from "./ui/pages/sql-readers";
import { cloudUpsellModule } from "./ui/upsell/CloudUpsellPage";

export interface OssModuleOptions {
  dataBrowser?: DataBrowserPageOptions;
  logs?: LogsPageOptions;
  env?: EnvPageOptions;
  keys?: KeysPageOptions;
  sqlReaders?: SqlReadersPageOptions;
  metrics?: MetricsPageOptions;
  /** Add the "Vitral Cloud" section (last in the navigation). Default `false`. */
  upsell?: boolean;
}

export function ossModules(options: OssModuleOptions = {}): ConsoleModule[] {
  const modules = [
    dataBrowserModule(options.dataBrowser),
    logsModule(options.logs),
    envModule(options.env),
    keysModule(options.keys),
    sqlReadersModule(options.sqlReaders),
    metricsModule(options.metrics),
  ];
  if (options.upsell === true) modules.push(cloudUpsellModule());
  return modules;
}

export function createOssConsole(options: OssModuleOptions = {}): ConsoleDefinition {
  return createConsole({ modules: ossModules(options) });
}
