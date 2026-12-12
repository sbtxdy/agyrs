import { isTestOnlyRs, extractProdEntries, splitTopLevelCommas } from "./source.mjs";

function stripLeadingRustAttrs(stmt) {
  let text = stmt.trim();
  while (text.startsWith("#[") || text.startsWith("#![")) {
    let i = text.startsWith("#![") ? 3 : 2;
    let depth = 1;
    while (i < text.length && depth > 0) {
      if (text[i] === "[") depth++;
      else if (text[i] === "]") depth--;
      i++;
    }
    if (depth !== 0) break;
    text = text.slice(i).trim();
  }
  return text;
}

function extractPubUseLeaves(stmt) {
  const m = stmt.match(/\bpub\s+use\s+([\s\S]*);$/);
  if (!m) return [];
  const out = [];
  function parseTree(node) {
    const s = node.trim();
    const brace = s.indexOf("{");
    if (brace === -1) {
      for (const seg of s.split(",")) {
        const t = seg.trim();
        if (!t || t === "self" || t === "*") continue;
        const asMatch = t.match(/\bas\s+([A-Za-z_][A-Za-z0-9_]*)$/);
        if (asMatch) {
          out.push(asMatch[1]);
        } else {
          const tail = t.split("::").pop().trim();
          if (tail && tail !== "self" && tail !== "*") out.push(tail);
        }
      }
      return;
    }
    let depth = 1;
    let i = brace + 1;
    while (i < s.length && depth > 0) {
      if (s[i] === "{") depth++;
      else if (s[i] === "}") depth--;
      i++;
    }
    const inner = s.slice(brace + 1, i - 1);
    for (const part of splitTopLevelCommas(inner)) {
      parseTree(part);
    }
  }
  parseTree(m[1].trim());
  return out;
}

function braceDelta(str) {
  let delta = 0;
  for (const ch of str) {
    if (ch === "{") delta++;
    else if (ch === "}") delta--;
  }
  return delta;
}

function collectTopLevelLibExports(libText, preEntries = null) {
  const prodEntries = preEntries ?? extractProdEntries(libText);
  const exports = [];
  let depth = 0;
  let stmt = "";
  let stmtLine = 1;

  for (const { lineNo, codeLine } of prodEntries) {
    const trimmed = codeLine.trim();
    if (!stmt && trimmed) stmtLine = lineNo;
    depth += braceDelta(codeLine);
    if (trimmed) {
      stmt += (stmt ? " " : "") + trimmed;
    }
    if (depth === 0 && stmt) {
      const clean = stripLeadingRustAttrs(stmt);
      if (/^pub\s+use\b/.test(clean) && clean.endsWith(";")) {
        for (const sym of extractPubUseLeaves(clean)) {
          exports.push({ sym, kind: "pub use", lineNo: stmtLine });
        }
      } else {
        const fnMatch = clean.match(/^pub\s+(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)/);
        const constMatch = clean.match(/^pub\s+const\s+([A-Za-z_][A-Za-z0-9_]*)/);
        const typeMatch = clean.match(/^pub\s+(?:struct|enum|trait|type)\s+([A-Za-z_][A-Za-z0-9_]*)/);
        if (fnMatch) {
          exports.push({ sym: fnMatch[1], kind: "pub fn", lineNo: stmtLine });
        } else if (constMatch) {
          exports.push({ sym: constMatch[1], kind: "pub const", lineNo: stmtLine });
        } else if (typeMatch) {
          exports.push({ sym: typeMatch[1], kind: "pub type", lineNo: stmtLine });
        }
      }
      if (stmt.endsWith(";") || stmt.endsWith("}") || !/^(?:pub|use|async|unsafe|fn|const|struct|enum|trait|type|#)/.test(stmt)) {
        stmt = "";
      }
    }
  }
  return exports;
}

function extractPubDeclSigs(prodCode) {
  const sigs = [];
  const lines = prodCode.split("\n");
  let depth = 0;
  let implCtx = null;
  let i = 0;
  while (i < lines.length) {
    const l = lines[i].trim();
    if (!l) {
      i++;
      continue;
    }

    if (depth === 0 && /^impl\b/.test(l)) {
      let buf = l;
      let j = i;
      while (j + 1 < lines.length && !buf.includes("{") && !buf.includes(";")) {
        j++;
        buf += " " + lines[j].trim();
        if (buf.length > 1500) break;
      }
      const braceIdx = buf.indexOf("{");
      if (braceIdx !== -1 && !buf.slice(0, braceIdx).includes(";")) {
        const header = buf.slice(0, braceIdx).trim();
        const dDelta = braceDelta(buf);
        if (dDelta > 0) {
          depth += dDelta;
          implCtx = { header, braceDepth: depth };
        }
        i = j + 1;
        continue;
      }
    }

    const inImplTop = implCtx !== null && depth === implCtx.braceDepth;
    const isPubBlock = depth === 0 && /^pub\s+(?:struct|enum|trait)\b/.test(l);
    const isPubItem =
      (depth === 0 || inImplTop) &&
      /^pub\s+(?:(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn|const|type)\b/.test(l);

    if (isPubBlock) {
      let buf = l;
      let j = i;
      let bDepth = braceDelta(buf);
      let sawBrace = buf.includes("{");
      while (j + 1 < lines.length && !(sawBrace ? bDepth === 0 : buf.includes(";"))) {
        j++;
        const nextLine = lines[j].trim();
        buf += " " + nextLine;
        bDepth += braceDelta(nextLine);
        if (nextLine.includes("{")) sawBrace = true;
        if (buf.length > 4000) break;
      }
      sigs.push(buf);
      i = j + 1;
      continue;
    }

    if (isPubItem) {
      let buf = l;
      let j = i;
      const isFn = /^pub\s+(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn\b/.test(l);
      let dDelta = braceDelta(buf);
      while (
        j + 1 < lines.length &&
        !buf.includes(";") &&
        !(isFn && buf.includes("{")) &&
        dDelta >= 0
      ) {
        j++;
        const nextLine = lines[j].trim();
        buf += " " + nextLine;
        dDelta += braceDelta(nextLine);
        if (buf.length > 1500) break;
      }
      sigs.push(inImplTop ? `${implCtx.header} ${buf}` : buf);
      depth = Math.max(0, depth + dDelta);
      if (implCtx && depth < implCtx.braceDepth) implCtx = null;
      i = j + 1;
      continue;
    }

    for (const ch of l) {
      if (ch === "{") depth++;
      else if (ch === "}") {
        depth = Math.max(0, depth - 1);
        if (implCtx && depth < implCtx.braceDepth) implCtx = null;
      }
    }
    i++;
  }
  return sigs;
}

/**
 * Flags top-level `lib.rs` `pub use`, `pub fn`, `pub const`, and `pub struct/enum/trait/type`
 * items that have zero references across other workspace crates, own integration tests/binaries,
 * repo scripts, or reachable public signatures.
 */
export function checkWorkspaceLibPubExports(crateFiles, extraConsumerTexts = []) {
  const issues = [];
  const byCrate = new Map();
  for (const file of crateFiles) {
    if (!byCrate.has(file.crateName)) byCrate.set(file.crateName, []);
    byCrate.get(file.crateName).push(file);
  }
  const extraJoined = extraConsumerTexts.join("\n");
  const isPascal = (s) => /^[A-Z][A-Za-z0-9_]*$/.test(s) && /[a-z]/.test(s);

  for (const [crateName, files] of byCrate) {
    const libFile = files.find((f) => f.rel.endsWith("/src/lib.rs"));
    if (!libFile) continue;
    const exports = collectTopLevelLibExports(libFile.text, libFile.prodEntries ?? null);
    if (exports.length === 0) continue;

    const consumerChunks = extraJoined ? [extraJoined] : [];
    const cratePubSigTokenSets = [];
    for (const [otherCrate, otherFiles] of byCrate) {
      for (const f of otherFiles) {
        const isOwnConsumer =
          f.rel.includes("/tests/") ||
          f.rel.endsWith("/src/main.rs") ||
          f.rel.includes("/src/bin/");
        if (otherCrate !== crateName || isOwnConsumer) {
          consumerChunks.push(f.text);
        } else if (f.rel.includes("/src/") && !isTestOnlyRs(f.rel, `crates/${crateName}/src`)) {
          const prodCode = f.prodCode ?? extractProdEntries(f.text).map((e) => e.codeLine).join("\n");
          for (const sig of extractPubDeclSigs(prodCode)) {
            cratePubSigTokenSets.push(new Set(sig.match(/[A-Za-z0-9_]+/g) ?? []));
          }
        }
      }
    }
    const consumerTokens = new Set(consumerChunks.join("\n").match(/[A-Za-z0-9_]+/g) ?? []);
    const used = new Set();
    for (const { sym } of exports) {
      if (consumerTokens.has(sym)) used.add(sym);
    }

    const typeCandidates = exports.filter((e) => isPascal(e.sym) && !used.has(e.sym));
    let changed = true;
    while (changed) {
      changed = false;
      for (const { sym } of typeCandidates) {
        if (used.has(sym)) continue;
        const reachable = cratePubSigTokenSets.some((tokens) => {
          if (!tokens.has(sym)) return false;
          for (const u of used) {
            if (tokens.has(u)) return true;
          }
          return false;
        });
        if (reachable) {
          used.add(sym);
          changed = true;
        }
      }
    }

    const reported = new Set();
    for (const { sym, kind, lineNo } of exports) {
      if (used.has(sym) || reported.has(sym)) continue;
      reported.add(sym);
      issues.push({
        rule: "UNUSED_LIB_PUB_EXPORT",
        location: `${libFile.rel}:${lineNo} exports unused public item '${sym}' (${kind})`,
        fix: `Narrow '${sym}' to pub(crate) / private (or #[cfg(test)]) if only used internally, or remove dead code.`,
      });
    }
  }
  return issues;
}
