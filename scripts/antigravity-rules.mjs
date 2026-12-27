// The names at the beginning of a rule bullet are its tool dependencies.
// Render from the observed tools, independently of the installer's selection.
export function renderToolRules(template, tools, readOnly) {
  const enabled = new Set(tools);
  let text = template.replace(/^- `([a-z_]+)`(?: \+ `([a-z_]+)`)?[^\n]*(?:\n|$)/gm,
    (bullet, name, also) => enabled.has(name) && (!also || enabled.has(also)) ? bullet : "");
  const jobs = [...enabled].filter(name => name.startsWith("job_")).sort();
  if (jobs.length) text += "\nAvailable background job tools include `" + jobs.join("`, `") + "`.\n";
  return readOnly ? text + "\n**Read-only MCP** is active. Respect these restrictions in host tools too.\n" : text;
}
