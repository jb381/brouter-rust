#!/usr/bin/env node
/**
 * Compare two frontend performance JSON files (schema v2 structured or v1 flat).
 *
 * Usage:
 *   node perf-compare.mjs --baseline baseline.json --current current.json \
 *     [--max-regression-pct 20] [--max-regression-abs-ms 15] \
 *     [--fail-on-regression] [--markdown-out diff.md]
 */

import fs from "node:fs";
import path from "node:path";

const USAGE = `Usage: node perf-compare.mjs --baseline <a.json> --current <b.json> [options]

Options:
  --baseline <file>              Baseline performance JSON (v1 or v2)
  --current <file>               Current performance JSON (v1 or v2)
  --max-regression-pct <n>       Relative regression threshold in percent (default: 20)
  --max-regression-abs-ms <n>    Absolute threshold in ms for *_ms latency metrics (default: 15)
  --fail-on-regression           Exit nonzero if any metric breaches both thresholds
  --markdown-out <file>          Write a GitHub-flavored Markdown comparison table
  --help, -h                     Show this help
`;

function parseArgs(argv) {
  const opts = {
    baseline: null,
    current: null,
    maxRegressionPct: 20,
    maxRegressionAbsMs: 15,
    failOnRegression: false,
    markdownOut: null,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const nextValue = () => {
      const value = argv[i + 1];
      if (value === undefined || value.startsWith("--")) {
        throw new Error(`Missing value for ${arg}`);
      }
      i += 1;
      return value;
    };
    const eqIndex = arg.indexOf("=");
    const flag = eqIndex > 0 ? arg.slice(0, eqIndex) : arg;
    const inlineValue = eqIndex > 0 ? arg.slice(eqIndex + 1) : undefined;
    const valueFor = () => (inlineValue !== undefined ? inlineValue : nextValue());

    switch (flag) {
      case "--baseline":
        opts.baseline = valueFor();
        break;
      case "--current":
        opts.current = valueFor();
        break;
      case "--max-regression-pct": {
        const parsed = Number(valueFor());
        if (!Number.isFinite(parsed) || parsed < 0) {
          throw new Error("--max-regression-pct must be a non-negative number");
        }
        opts.maxRegressionPct = parsed;
        break;
      }
      case "--max-regression-abs-ms": {
        const parsed = Number(valueFor());
        if (!Number.isFinite(parsed) || parsed < 0) {
          throw new Error("--max-regression-abs-ms must be a non-negative number");
        }
        opts.maxRegressionAbsMs = parsed;
        break;
      }
      case "--fail-on-regression":
        opts.failOnRegression = true;
        break;
      case "--markdown-out":
        opts.markdownOut = valueFor();
        break;
      case "--help":
      case "-h":
        console.log(USAGE);
        process.exit(0);
        break;
      default:
        throw new Error(`Unknown option: ${arg}`);
    }
  }
  if (!opts.baseline || !opts.current) {
    throw new Error("Both --baseline and --current are required");
  }
  return opts;
}

function round2(value) {
  if (typeof value !== "number" || !Number.isFinite(value)) return 0;
  return Math.round(value * 100) / 100;
}

function flattenValue(obj, prefix, out, skipped) {
  if (obj === null || obj === void 0 || typeof obj !== "object") return;
  if (Array.isArray(obj)) return;
  if (obj.skipped === true) {
    skipped.push({
      key: prefix || "(root)",
      reason: typeof obj.reason === "string" ? obj.reason : "skipped",
    });
    return;
  }
  for (const [key, value] of Object.entries(obj)) {
    const fullKey = prefix ? `${prefix}.${key}` : key;
    if (typeof value === "number" && Number.isFinite(value)) {
      out[fullKey] = value;
    } else if (value && typeof value === "object" && !Array.isArray(value)) {
      flattenValue(value, fullKey, out, skipped);
    }
  }
}

function extractMetrics(doc) {
  const skipped = [];
  let source = doc;
  if (doc && typeof doc === "object") {
    if (doc.metrics && typeof doc.metrics === "object") {
      source = doc.metrics;
    } else if (doc.summary_flat && typeof doc.summary_flat === "object") {
      source = doc.summary_flat;
    }
  }
  const out = {};
  flattenValue(source, "", out, skipped);
  return { metrics: out, skipped };
}

function metricDirection(key) {
  const lower = key.toLowerCase();
  if (
    /(throughput|bandwidth|mb_s|mb\/s|fps|frames_per_sec|_per_sec$)/.test(lower) ||
    /(^|\.)frames$/.test(lower)
  ) {
    return "higher";
  }
  return "lower";
}

function isMillisecondMetric(key) {
  const lower = key.toLowerCase();
  return /_ms$/.test(lower) || /_ms_/.test(lower) || /(^|\.)ms$/.test(lower);
}

function formatNumber(value) {
  if (typeof value !== "number" || !Number.isFinite(value)) return "n/a";
  if (Number.isInteger(value)) return String(value);
  const rounded = round2(value);
  return Number.isInteger(rounded) ? String(rounded) : rounded.toFixed(2).replace(/0+$/, "").replace(/\.$/, "");
}

function formatSigned(value) {
  if (typeof value !== "number" || !Number.isFinite(value)) return "n/a";
  const rounded = round2(value);
  const text = formatNumber(Math.abs(rounded));
  if (rounded > 0) return `+${text}`;
  if (rounded < 0) return `-${text}`;
  return "0";
}

function formatPct(value) {
  if (value === null) return "n/a";
  if (!Number.isFinite(value)) return "+∞%";
  const rounded = round2(value);
  const sign = rounded > 0 ? "+" : rounded < 0 ? "-" : "";
  return `${sign}${Math.abs(rounded).toFixed(1)}%`;
}

function compareMetrics(baselineDoc, currentDoc, opts) {
  const baselineExtract = extractMetrics(baselineDoc);
  const currentExtract = extractMetrics(currentDoc);
  const base = baselineExtract.metrics;
  const cur = currentExtract.metrics;

  const warnings = [];
  const fixtures = {
    baseline: baselineDoc?.fixture_mode ?? null,
    current: currentDoc?.fixture_mode ?? null,
  };
  if (fixtures.baseline && fixtures.current && fixtures.baseline !== fixtures.current) {
    warnings.push(
      `Fixture mode mismatch: baseline=${fixtures.baseline}, current=${fixtures.current}; comparison may not be meaningful.`
    );
  }
  for (const item of baselineExtract.skipped) {
    warnings.push(`Skipped metric in baseline: ${item.key} (${item.reason})`);
  }
  for (const item of currentExtract.skipped) {
    warnings.push(`Skipped metric in current: ${item.key} (${item.reason})`);
  }

  const baseKeys = Object.keys(base);
  const curKeys = Object.keys(cur);
  const baseKeySet = new Set(baseKeys);
  const curKeySet = new Set(curKeys);
  const missingInCurrent = baseKeys.filter((key) => !curKeySet.has(key)).sort();
  const newInCurrent = curKeys.filter((key) => !baseKeySet.has(key)).sort();
  if (missingInCurrent.length > 0) {
    warnings.push(`Missing in current: ${missingInCurrent.join(", ")}`);
  }
  if (newInCurrent.length > 0) {
    warnings.push(`Only in current (new): ${newInCurrent.join(", ")}`);
  }

  const allKeys = Array.from(new Set([...baseKeys, ...curKeys])).sort();
  const rows = [];
  for (const key of allKeys) {
    const inBase = Object.prototype.hasOwnProperty.call(base, key);
    const inCur = Object.prototype.hasOwnProperty.call(cur, key);
    if (!inBase || !inCur) {
      rows.push({
        key,
        baseline: inBase ? base[key] : null,
        current: inCur ? cur[key] : null,
        delta: null,
        changePct: null,
        direction: metricDirection(key),
        status: inBase ? "removed" : "new",
        absThreshold: isMillisecondMetric(key) ? opts.maxRegressionAbsMs : 0,
        worseDelta: null,
        worsePct: null,
      });
      continue;
    }

    const b = base[key];
    const c = cur[key];
    const direction = metricDirection(key);
    const delta = round2(c - b);
    let changePct;
    if (b === 0) {
      changePct = c === 0 ? 0 : null;
    } else {
      changePct = ((c - b) / Math.abs(b)) * 100;
    }

    const worseDelta = direction === "lower" ? c - b : b - c;
    let worsePct;
    if (b === 0) {
      worseDelta > 0 ? (worsePct = Number.POSITIVE_INFINITY) : (worsePct = 0);
    } else {
      worsePct = (worseDelta / Math.abs(b)) * 100;
    }

    const absThreshold = isMillisecondMetric(key) ? opts.maxRegressionAbsMs : 0;
    const breachesPct = worsePct > opts.maxRegressionPct;
    const breachesAbs = worseDelta > absThreshold;
    let status;
    if (worseDelta === 0) {
      status = "same";
    } else if (worseDelta < 0) {
      status = "better";
    } else if (breachesPct && breachesAbs) {
      status = "regression";
    } else {
      status = "worse";
    }

    rows.push({
      key,
      baseline: b,
      current: c,
      delta,
      changePct,
      direction,
      status,
      absThreshold,
      worseDelta: round2(worseDelta),
      worsePct,
    });
  }

  return { rows, warnings, fixtures };
}

function statusBadge(status) {
  switch (status) {
    case "same":
      return "✅ OK";
    case "better":
      return "✅ Better";
    case "worse":
      return "⚠️ Within threshold";
    case "regression":
      return "❌ Regression";
    case "new":
      return "🆕 New";
    case "removed":
      return "➖ Missing";
    default:
      return status;
  }
}

function directionBadge(direction) {
  return direction === "higher" ? "higher-is-better" : "lower-is-better";
}

function buildMarkdown(result, opts) {
  const lines = [];
  lines.push("# Frontend Performance Comparison");
  lines.push("");
  lines.push(`- Baseline: \`${opts.baseline}\``);
  lines.push(`- Current: \`${opts.current}\``);
  lines.push(`- Thresholds: > ${opts.maxRegressionPct}% relative regression, > ${opts.maxRegressionAbsMs} ms absolute regression (ms metrics)`);
  lines.push(
    `- Fixture mode: baseline=\`${result.fixtures.baseline ?? "unknown"}\`, current=\`${result.fixtures.current ?? "unknown"}\``
  );
  lines.push("");
  if (result.warnings.length > 0) {
    for (const warning of result.warnings) {
      lines.push(`> ⚠️ ${warning}`);
    }
    lines.push("");
  }
  lines.push("| Metric | Baseline | Current | Delta | % Change | Direction | Status |");
  lines.push("|---|---:|---:|---:|---:|---|---|");
  for (const row of result.rows) {
    lines.push(
      `| \`${row.key}\` | ${formatNumber(row.baseline)} | ${formatNumber(row.current)} | ${formatSigned(row.delta)} | ${formatPct(row.changePct)} | ${directionBadge(row.direction)} | ${statusBadge(row.status)} |`
    );
  }
  lines.push("");
  const regressions = result.rows.filter((row) => row.status === "regression");
  lines.push(
    `**Summary:** ${result.rows.length} metrics compared, ${regressions.length} regression(s), ${result.rows.filter((r) => r.status === "better").length} improved, ${result.rows.filter((r) => r.status === "worse").length} within threshold, ${result.rows.filter((r) => r.status === "new" || r.status === "removed").length} missing/new.`
  );
  lines.push("");
  return lines.join("\n");
}

function padRight(text, width) {
  const value = String(text);
  return value.length >= width ? value : value + " ".repeat(width - value.length);
}

function padLeft(text, width) {
  const value = String(text);
  return value.length >= width ? value : " ".repeat(width - value.length) + value;
}

function printTerminalTable(result) {
  const headers = ["Metric", "Baseline", "Current", "Delta", "% Change", "Direction", "Status"];
  const data = result.rows.map((row) => [
    row.key,
    formatNumber(row.baseline),
    formatNumber(row.current),
    formatSigned(row.delta),
    formatPct(row.changePct),
    row.direction,
    statusBadge(row.status),
  ]);
  const widths = headers.map((header, col) =>
    Math.max(header.length, ...data.map((cells) => String(cells[col]).length))
  );
  const formatRow = (cells) =>
    cells
      .map((cell, col) => {
        if (col === 0 || col === 5 || col === 6) return padRight(cell, widths[col]);
        return padLeft(cell, widths[col]);
      })
      .join("  ");
  console.log(formatRow(headers));
  console.log(widths.map((width) => "-".repeat(width)).join("  "));
  for (const cells of data) console.log(formatRow(cells));
}

function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(`Error: ${err.message}`);
    console.error(USAGE);
    process.exit(2);
  }

  let baselineDoc;
  let currentDoc;
  try {
    baselineDoc = JSON.parse(fs.readFileSync(opts.baseline, "utf-8"));
  } catch (err) {
    console.error(`Error reading baseline JSON ${opts.baseline}: ${err.message}`);
    process.exit(2);
  }
  try {
    currentDoc = JSON.parse(fs.readFileSync(opts.current, "utf-8"));
  } catch (err) {
    console.error(`Error reading current JSON ${opts.current}: ${err.message}`);
    process.exit(2);
  }

  const result = compareMetrics(baselineDoc, currentDoc, opts);
  for (const warning of result.warnings) {
    console.warn(`Warning: ${warning}`);
  }
  if (result.warnings.length > 0) console.warn("");

  printTerminalTable(result);
  const regressions = result.rows.filter((row) => row.status === "regression");
  const improved = result.rows.filter((row) => row.status === "better");
  console.log("");
  console.log(
    `Summary: ${result.rows.length} metrics compared, ${regressions.length} regression(s), ${improved.length} improved, ${result.rows.filter((r) => r.status === "worse").length} worse within threshold, ${result.rows.filter((r) => r.status === "new" || r.status === "removed").length} new/missing.`
  );

  if (opts.markdownOut) {
    const markdown = buildMarkdown(result, opts);
    fs.mkdirSync(path.dirname(path.resolve(opts.markdownOut)), { recursive: true });
    fs.writeFileSync(opts.markdownOut, markdown, "utf-8");
    console.log(`Markdown report written to ${opts.markdownOut}`);
  }

  if (opts.failOnRegression && regressions.length > 0) {
    console.error(
      `Failing due to ${regressions.length} performance regression(s): ${regressions
        .map((row) => row.key)
        .join(", ")}`
    );
    process.exit(1);
  }
}

main();
