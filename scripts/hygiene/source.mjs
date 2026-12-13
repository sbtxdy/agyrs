import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const ROOT = path.resolve(__dirname, "../..");

export const errors = [];
const rsFileCache = new Map();
const crateSrcRsCache = new Map();

export function addError(rule, location, fix) {
  errors.push(`[${rule}] ${location}\n  -> Fix: ${fix}`);
}

export function addIssues(issues) {
  for (const issue of issues) {
    addError(issue.rule, issue.location, issue.fix);
  }
}

export function toPosix(p) {
  return path.relative(ROOT, p).split(path.sep).join("/");
}

export function readUtf8(filePath) {
  return fs.readFileSync(filePath, "utf8");
}

export function lineIndexAt(text, offset) {
  let count = 0;
  for (let i = 0; i < offset; i++) {
    if (text.charCodeAt(i) === 10) count++;
  }
  return count;
}

export function getRsFile(filePath) {
  const abs = path.resolve(filePath);
  let entry = rsFileCache.get(abs);
  if (!entry) {
    const raw = readUtf8(abs);
    let stripped = null;
    let prodEntries = null;
    let prodCodeJoined = null;
    let prodRawJoined = null;
    entry = {
      abs,
      rel: toPosix(abs),
      raw,
      get stripped() {
        return (stripped ??= stripRustLex(raw, { maskStrings: true }));
      },
      get prodEntries() {
        return (prodEntries ??= extractProdEntriesFrom(raw, this.stripped));
      },
      get prodCodeJoined() {
        return (prodCodeJoined ??= this.prodEntries.map((e) => e.codeLine).join("\n"));
      },
      get prodRawJoined() {
        return (prodRawJoined ??= this.prodEntries.map((e) => e.rawLine).join("\n"));
      },
    };
    rsFileCache.set(abs, entry);
  }
  return entry;
}

export function clearSourceCaches() {
  rsFileCache.clear();
  crateSrcRsCache.clear();
}

export function getSrcRsFiles(srcDir) {
  const absDir = path.resolve(srcDir);
  let list = crateSrcRsCache.get(absDir);
  if (!list) {
    list = walkFiles(absDir, (_, n) => n.endsWith(".rs")).map((abs) => ({
      abs,
      rel: toPosix(abs),
      relInSrc: path.relative(absDir, abs).split(path.sep),
      testOnly: isTestOnlyRs(abs, absDir),
    }));
    crateSrcRsCache.set(absDir, list);
  }
  return list;
}

export function getManagedDocFiles(rootDir = ROOT) {
  return [
    path.join(rootDir, "AGENTS.md"),
    path.join(rootDir, "README.md"),
    path.join(rootDir, "README.zh-CN.md"),
    path.join(rootDir, "CONTRIBUTING.md"),
    path.join(rootDir, "SECURITY.md"),
    path.join(rootDir, "CHANGELOG.md"),
    ...walkFiles(path.join(rootDir, "docs"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(rootDir, "specs"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(rootDir, "scripts"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(rootDir, "plugin"), (_, n) => n.endsWith(".md")),
    ...walkFiles(path.join(rootDir, "skills"), (_, n) => n.endsWith(".md")),
  ].filter((p) => fs.existsSync(p));
}

export function splitFileLines(text) {
  if (!text) return [];
  return text.replace(/\r?\n$/, "").split(/\r?\n/);
}

export function countLines(text) {
  return splitFileLines(text).length;
}

export function walkFiles(dir, predicate = () => true) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  const stack = [dir];
  while (stack.length > 0) {
    const cur = stack.pop();
    for (const ent of fs.readdirSync(cur, { withFileTypes: true })) {
      const full = path.join(cur, ent.name);
      if (ent.isDirectory()) {
        if (ent.name === "target" || ent.name === ".git" || ent.name === "node_modules") {
          continue;
        }
        stack.push(full);
      } else if (ent.isFile() && predicate(full, ent.name)) {
        out.push(full);
      }
    }
  }
  out.sort();
  return out;
}

export function isTestOnlyRs(filePath, srcDir) {
  const relParts = path.relative(srcDir, filePath).split(path.sep);
  if (relParts.includes("tests")) return true;
  const base = path.basename(filePath);
  return (
    base === "tests.rs" ||
    base === "test_support.rs" ||
    base === "test_helpers.rs" ||
    base.endsWith("_tests.rs") ||
    base.endsWith("_test.rs")
  );
}

/**
 * Returns the exclusive end index of a Rust string, raw string (`r"..."`, `r#"..."#`,
 * `br#"..."#`, `cr#"..."#`), or char literal (`'a'`, `'\n'`, `'\u{...}'`, preserving
 * lifetimes like `'a` / `'static`) starting at `i`, or -1 if `src[i]` does not start one.
 */
export function findRustLiteralEnd(src, i) {
  const n = src.length;
  const ch = src[i];
  const next = i + 1 < n ? src[i + 1] : "";
  const isRawPrefix =
    (ch === "r" || ((ch === "b" || ch === "c") && next === "r")) &&
    (i === 0 || !/[A-Za-z0-9_]/.test(src[i - 1]));
  if (isRawPrefix) {
    let j = ch === "r" ? i + 1 : i + 2;
    let hashes = 0;
    while (j < n && src[j] === "#") {
      hashes += 1;
      j += 1;
    }
    if (j < n && src[j] === '"') {
      j += 1;
      while (j < n) {
        if (src[j] === '"') {
          let matched = 0;
          while (matched < hashes && j + 1 + matched < n && src[j + 1 + matched] === "#") {
            matched += 1;
          }
          if (matched === hashes) return j + 1 + hashes;
        }
        j += 1;
      }
      return n;
    }
  }
  if (ch === '"') {
    let j = i + 1;
    while (j < n) {
      if (src[j] === "\\") {
        j = Math.min(n, j + 2);
        continue;
      }
      if (src[j] === '"') return j + 1;
      j += 1;
    }
    return n;
  }
  if (ch === "'") {
    if (next === "\\" && i + 2 < n && src[i + 2] !== "\n") {
      let j = i + 3;
      while (j < n && src[j] !== "\n") {
        const c = src[j];
        j += 1;
        if (c === "'") break;
      }
      return j;
    }
    if (i + 2 < n && src[i + 2] === "'" && next !== "\n") {
      return i + 3;
    }
  }
  return -1;
}

/**
 * Strips Rust comments (and optionally strings/raw strings/char literals when
 * `maskStrings` is true) while preserving exact line breaks so line numbers stay 1:1.
 */
export function stripRustLex(src, { maskStrings = true } = {}) {
  const out = [];
  const n = src.length;
  let i = 0;
  let plainStart = 0;
  const flushPlain = (end) => {
    if (end > plainStart) out.push(src.slice(plainStart, end));
  };

  while (i < n) {
    const ch = src[i];
    const next = i + 1 < n ? src[i + 1] : "";

    if (ch === "/" && next === "/") {
      flushPlain(i);
      const start = i;
      i += 2;
      while (i < n && src[i] !== "\n") i += 1;
      out.push(" ".repeat(i - start));
      plainStart = i;
      continue;
    }

    if (ch === "/" && next === "*") {
      flushPlain(i);
      const start = i;
      let depth = 1;
      i += 2;
      while (i < n && depth > 0) {
        if (src[i] === "/" && i + 1 < n && src[i + 1] === "*") {
          depth += 1;
          i += 2;
        } else if (src[i] === "*" && i + 1 < n && src[i + 1] === "/") {
          depth -= 1;
          i += 2;
        } else {
          i += 1;
        }
      }
      out.push(src.slice(start, i).replace(/[^\n]/g, " "));
      plainStart = i;
      continue;
    }

    const litEnd = findRustLiteralEnd(src, i);
    if (litEnd !== -1) {
      if (maskStrings) {
        flushPlain(i);
        out.push(src.slice(i, litEnd).replace(/[^\n]/g, " "));
        plainStart = litEnd;
      }
      i = litEnd;
      continue;
    }

    i += 1;
  }

  flushPlain(n);
  return out.join("");
}

function isCfgTestPredicate(inner) {
  const compact = inner.replace(/\s+/g, "");
  if (compact === "test") return true;
  if (!compact.startsWith("all(") || !compact.endsWith(")")) return false;
  const allArgs = compact.slice(4, -1);
  let depth = 0;
  let start = 0;
  for (let i = 0; i < allArgs.length; i++) {
    const ch = allArgs[i];
    if (ch === "(") depth++;
    else if (ch === ")") depth = Math.max(0, depth - 1);
    else if (ch === "," && depth === 0) {
      if (allArgs.slice(start, i) === "test") return true;
      start = i + 1;
    }
  }
  return allArgs.slice(start) === "test";
}

function matchCfgTestAt(codeLines, startIdx) {
  const firstLine = codeLines[startIdx] ?? "";
  const head = firstLine.match(/^\s*#\s*\[\s*cfg\s*\(/);
  if (!head) return null;
  let parenDepth = 1;
  let inner = "";
  let lineIdx = startIdx;
  let pos = head[0].length;

  while (lineIdx < codeLines.length && parenDepth > 0) {
    const line = codeLines[lineIdx] ?? "";
    while (pos < line.length && parenDepth > 0) {
      const ch = line[pos];
      if (ch === "(") parenDepth++;
      else if (ch === ")") parenDepth--;
      if (parenDepth > 0) inner += ch;
      pos++;
    }
    if (parenDepth > 0) {
      lineIdx++;
      pos = 0;
    }
  }
  if (parenDepth !== 0 || !isCfgTestPredicate(inner)) return null;

  while (lineIdx < codeLines.length) {
    const line = codeLines[lineIdx] ?? "";
    while (pos < line.length && /\s/.test(line[pos])) pos++;
    if (pos < line.length) {
      if (line[pos] !== "]") return null;
      return { endLineIdx: lineIdx, rest: line.slice(pos + 1) };
    }
    lineIdx++;
    pos = 0;
  }
  return null;
}

/**
 * Extracts only production lines from a Rust source file, skipping every
 * test-only `#[cfg(test)]` / `#[cfg(all(..., test, ...))]`-annotated item
 * without truncating production code that follows.
 */
export function extractProdEntries(rawText) {
  return extractProdEntriesFrom(rawText, stripRustLex(rawText, { maskStrings: true }));
}

function extractProdEntriesFrom(rawText, strippedText) {
  const rawLines = splitFileLines(rawText);
  const codeLines = splitFileLines(strippedText);
  const entries = [];

  let skipping = false;
  let seenBrace = false;
  let braceDepth = 0;
  let pendingAttrBracketDepth = 0;
  let itemBracketDepth = 0;

  function scanItemText(segment) {
    let idx = 0;
    while (idx < segment.length && skipping) {
      const ch = segment[idx];
      if (
        !seenBrace &&
        pendingAttrBracketDepth === 0 &&
        itemBracketDepth === 0 &&
        ch === "#" &&
        segment[idx + 1] === "["
      ) {
        pendingAttrBracketDepth = 1;
        idx += 2;
        continue;
      }
      if (pendingAttrBracketDepth > 0) {
        if (ch === "[") pendingAttrBracketDepth++;
        else if (ch === "]") pendingAttrBracketDepth--;
        idx++;
        continue;
      }
      if (ch === "{") {
        seenBrace = true;
        braceDepth++;
      } else if (ch === "}") {
        if (braceDepth > 0) braceDepth--;
        if (seenBrace && braceDepth === 0) {
          skipping = false;
          seenBrace = false;
          itemBracketDepth = 0;
        }
      } else if (!seenBrace && ch === "[") {
        itemBracketDepth++;
      } else if (!seenBrace && ch === "]") {
        if (itemBracketDepth > 0) itemBracketDepth--;
      } else if (!seenBrace && itemBracketDepth === 0 && ch === ";") {
        skipping = false;
      }
      idx++;
    }
  }

  for (let i = 0; i < rawLines.length; i++) {
    const rawLine = rawLines[i];
    const codeLine = codeLines[i] ?? "";

    if (!skipping) {
      const matched = matchCfgTestAt(codeLines, i);
      if (matched !== null) {
        skipping = true;
        seenBrace = false;
        braceDepth = 0;
        pendingAttrBracketDepth = 0;
        itemBracketDepth = 0;
        i = matched.endLineIdx;
        if (matched.rest.trim().length > 0) {
          scanItemText(matched.rest);
        }
        continue;
      }
      entries.push({ lineNo: i + 1, rawLine, codeLine });
    } else {
      scanItemText(codeLine);
    }
  }

  return entries;
}

export function splitTopLevelCommas(body) {
  const parts = [];
  let depth = 0;
  let start = 0;
  for (let i = 0; i < body.length; i++) {
    const ch = body[i];
    if (ch === "{") depth++;
    else if (ch === "}") depth--;
    else if (ch === "," && depth === 0) {
      parts.push(body.slice(start, i));
      start = i + 1;
    }
  }
  parts.push(body.slice(start));
  return parts;
}
