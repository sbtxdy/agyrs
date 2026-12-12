import fs from "node:fs";
import {
  addError,
  getRsFile,
  getSrcRsFiles,
  splitTopLevelCommas,
} from "./source.mjs";

function collectSuperGroupTargets(body, remainingHops, targets) {
  for (const part of splitTopLevelCommas(body)) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    let cursor = trimmed;
    let hops = remainingHops;
    while (cursor.startsWith("super::")) {
      hops--;
      cursor = cursor.slice("super::".length).trimStart();
    }
    if (cursor.startsWith("{") && cursor.endsWith("}")) {
      if (hops >= 0) {
        collectSuperGroupTargets(cursor.slice(1, -1), hops, targets);
      }
      continue;
    }
    if (hops === 0) {
      const seg = cursor.match(/^([a-zA-Z0-9_]+)/);
      if (seg && seg[1] !== "self" && seg[1] !== "super") {
        targets.add(seg[1]);
      }
    }
  }
}

function scanSuperTargets(prodCodeText, baseDepth, targets) {
  let braceDepth = 0;
  const inlineModDepths = [];
  let expectModName = false;
  let pendingModBody = false;

  const isIdentStart = (ch) =>
    (ch >= "a" && ch <= "z") || (ch >= "A" && ch <= "Z") || ch === "_";
  const isIdentChar = (ch) => isIdentStart(ch) || (ch >= "0" && ch <= "9");

  let i = 0;
  let prevNonWs = "";
  let prevWasDoubleColon = false;
  while (i < prodCodeText.length) {
    const ch = prodCodeText[i];
    if (ch === " " || ch === "\t" || ch === "\r" || ch === "\n") {
      i++;
      continue;
    }
    if (ch === ":" && prodCodeText[i + 1] === ":") {
      prevNonWs = ":";
      prevWasDoubleColon = true;
      expectModName = false;
      pendingModBody = false;
      i += 2;
      continue;
    }
    if (ch === "{") {
      braceDepth++;
      if (pendingModBody) {
        inlineModDepths.push(braceDepth);
        pendingModBody = false;
      }
      expectModName = false;
      prevNonWs = "{";
      prevWasDoubleColon = false;
      i++;
      continue;
    }
    if (ch === "}") {
      if (
        inlineModDepths.length > 0 &&
        inlineModDepths[inlineModDepths.length - 1] === braceDepth
      ) {
        inlineModDepths.pop();
      }
      if (braceDepth > 0) braceDepth--;
      expectModName = false;
      pendingModBody = false;
      prevNonWs = "}";
      prevWasDoubleColon = false;
      i++;
      continue;
    }
    if (ch === ";") {
      expectModName = false;
      pendingModBody = false;
      prevNonWs = ";";
      prevWasDoubleColon = false;
      i++;
      continue;
    }
    if (isIdentStart(ch)) {
      const start = i;
      while (i < prodCodeText.length && isIdentChar(prodCodeText[i])) i++;
      const word = prodCodeText.slice(start, i);

      if (expectModName) {
        expectModName = false;
        pendingModBody = true;
        prevNonWs = word;
        prevWasDoubleColon = false;
        continue;
      }
      if (word === "mod" && prevNonWs !== "." && prevNonWs !== "#" && !prevWasDoubleColon) {
        expectModName = true;
        pendingModBody = false;
        prevNonWs = word;
        prevWasDoubleColon = false;
        continue;
      }
      pendingModBody = false;

      if (word === "super" && prevNonWs !== "." && prevNonWs !== "#" && !prevWasDoubleColon) {
        let cursor = i;
        let hops = 0;
        let matched = true;
        while (matched) {
          let ws = cursor;
          while (ws < prodCodeText.length && /\s/.test(prodCodeText[ws])) ws++;
          if (prodCodeText[ws] === ":" && prodCodeText[ws + 1] === ":") {
            hops++;
            cursor = ws + 2;
            while (cursor < prodCodeText.length && /\s/.test(prodCodeText[cursor])) cursor++;
            if (
              prodCodeText.startsWith("super", cursor) &&
              !isIdentChar(prodCodeText[cursor + 5] ?? "")
            ) {
              cursor += 5;
              continue;
            }
          }
          matched = false;
        }
        if (hops > 0) {
          const effectiveDepth = baseDepth + inlineModDepths.length;
          if (prodCodeText[cursor] === "{") {
            let grpDepth = 1;
            let grpEnd = cursor + 1;
            while (grpEnd < prodCodeText.length && grpDepth > 0) {
              if (prodCodeText[grpEnd] === "{") grpDepth++;
              else if (prodCodeText[grpEnd] === "}") grpDepth--;
              grpEnd++;
            }
            if (grpDepth === 0 && hops <= effectiveDepth) {
              collectSuperGroupTargets(
                prodCodeText.slice(cursor + 1, grpEnd - 1),
                effectiveDepth - hops,
                targets
              );
              i = grpEnd;
              prevNonWs = "}";
              prevWasDoubleColon = false;
              continue;
            }
          } else if (hops === effectiveDepth && isIdentStart(prodCodeText[cursor] ?? "")) {
            let identEnd = cursor;
            while (identEnd < prodCodeText.length && isIdentChar(prodCodeText[identEnd])) {
              identEnd++;
            }
            const seg = prodCodeText.slice(cursor, identEnd);
            if (seg !== "self" && seg !== "super") {
              targets.add(seg);
            }
            i = identEnd;
            prevNonWs = seg;
            prevWasDoubleColon = false;
            continue;
          } else {
            i = cursor;
            prevNonWs = ":";
            prevWasDoubleColon = true;
            continue;
          }
        }
      }

      prevNonWs = word;
      prevWasDoubleColon = false;
      continue;
    }

    expectModName = false;
    pendingModBody = false;
    prevNonWs = ch;
    prevWasDoubleColon = false;
    i++;
  }
}

export function extractCrateTargets(prodCodeText, { includeSuper = false, moduleDepth = 0 } = {}) {
  const targets = new Set();

  for (const m of prodCodeText.matchAll(/\bcrate::([a-zA-Z0-9_]+)/g)) {
    targets.add(m[1]);
  }
  for (const m of prodCodeText.matchAll(/\buse\s+crate::\{([\s\S]*?)\}\s*;/g)) {
    for (const part of splitTopLevelCommas(m[1])) {
      const seg = part.trim().match(/^([a-zA-Z0-9_]+)/);
      if (seg && seg[1] !== "self" && seg[1] !== "super") {
        targets.add(seg[1]);
      }
    }
  }

  const baseDepth = moduleDepth > 0 ? moduleDepth : includeSuper ? 1 : 0;
  if (baseDepth > 0) {
    scanSuperTargets(prodCodeText, baseDepth, targets);
  }

  return targets;
}

function tarjanScc(nodes, adj) {
  let index = 0;
  const indices = new Map();
  const lowlink = new Map();
  const onStack = new Set();
  const stack = [];
  const sccs = [];

  function strongConnect(v) {
    indices.set(v, index);
    lowlink.set(v, index);
    index++;
    stack.push(v);
    onStack.add(v);

    for (const w of [...adj.get(v)].sort()) {
      if (!indices.has(w)) {
        strongConnect(w);
        lowlink.set(v, Math.min(lowlink.get(v), lowlink.get(w)));
      } else if (onStack.has(w)) {
        lowlink.set(v, Math.min(lowlink.get(v), indices.get(w)));
      }
    }

    if (lowlink.get(v) === indices.get(v)) {
      const comp = [];
      while (true) {
        const w = stack.pop();
        onStack.delete(w);
        comp.push(w);
        if (w === v) break;
      }
      sccs.push(comp.sort());
    }
  }

  for (const v of nodes) {
    if (!indices.has(v)) {
      strongConnect(v);
    }
  }
  return sccs;
}

function findShortestCycleInScc(scc, adj) {
  const members = new Set(scc);
  const start = scc[0];
  const queue = [[start, [start]]];
  const visited = new Set([start]);

  while (queue.length > 0) {
    const [node, pathNodes] = queue.shift();
    for (const next of [...adj.get(node)].sort()) {
      if (!members.has(next)) continue;
      if (next === start) {
        return [...pathNodes, start];
      }
      if (!visited.has(next)) {
        visited.add(next);
        queue.push([next, [...pathNodes, next]]);
      }
    }
  }
  return [...scc, start];
}

export function checkIntraCrateModuleCycles(crateName, srcDir) {
  const mods = new Set();
  for (const ent of fs.readdirSync(srcDir, { withFileTypes: true })) {
    if (
      ent.name === "lib.rs" ||
      ent.name === "main.rs" ||
      ent.name === "tests" ||
      ent.name === "tests.rs" ||
      ent.name.endsWith("_tests.rs")
    ) {
      continue;
    }
    if (ent.isDirectory()) mods.add(ent.name);
    else if (ent.isFile() && ent.name.endsWith(".rs")) mods.add(ent.name.slice(0, -3));
  }

  const adj = new Map([...mods].map((m) => [m, new Set()]));
  for (const f of getSrcRsFiles(srcDir)) {
    if (f.testOnly) continue;
    const top = f.relInSrc[0];
    const m = f.relInSrc.length === 1 ? top.slice(0, -3) : top;
    if (!mods.has(m)) continue;
    const lastSeg = f.relInSrc[f.relInSrc.length - 1];
    const moduleDepth = lastSeg === "mod.rs" ? f.relInSrc.length - 1 : f.relInSrc.length;
    for (const target of extractCrateTargets(getRsFile(f.abs).prodCodeJoined, { moduleDepth })) {
      if (mods.has(target) && target !== m) {
        adj.get(m).add(target);
      }
    }
  }

  const sortedMods = [...mods].sort();
  const sccs = tarjanScc(sortedMods, adj).filter((comp) => comp.length >= 2);
  const canonicalCycles = sccs
    .map((comp) => `${crateName}: ${findShortestCycleInScc(comp, adj).join(" -> ")}`)
    .sort();

  for (const cyc of canonicalCycles) {
    addError(
      "INTRA_CRATE_CYCLE",
      cyc,
      "Break this mutual module import by extracting shared types/helpers into a lower-level module or moving orchestration upward."
    );
  }
}
