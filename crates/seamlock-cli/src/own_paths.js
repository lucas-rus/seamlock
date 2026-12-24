
// Appended to the OpenCode plugins, which import `existsSync`, `join` and `sep`.
//
// An agent's worktree lies inside the project folder, and an AI sometimes takes
// that folder for its workspace: its work would land in the person's files and
// be missing from its own. The returned function leads such paths of a tool
// call back into the worktree, at no cost to the AI. Left alone: git's and
// Seamlock's own folders and, except when writing, what exists only in the
// project folder (`node_modules`, `.env`).
function seamlockOwnPaths(project, worktree) {
  if (!project || !worktree || !worktree.startsWith(project + sep)) return () => {};
  const windows = sep === "\\";
  const slashes = (path) => path.split("\\").join("/");
  const spellings = [project];
  if (windows) {
    spellings.push(slashes(project));
    spellings.push(slashes(project).replace(/^[A-Za-z]:/, (drive) => "/" + drive[0].toLowerCase()));
  }
  const literal = (text) => text.replace(/[^\w\s]/g, (c) => "\\" + c);
  const inProject = new RegExp(
    "(^|[^\\w./\\\\-])(" +
      spellings.map(literal).join("|") +
      ")((?:[\\\\/][^\\s\"'`;|&<>():,]*)?)(?![\\w.-])",
    windows ? "gi" : "g",
  );
  const exists = (root, rest) => existsSync(join(root, rest.replace(/[*?[{].*$/, "")));
  const correct = (text, writing) =>
    text.replace(inProject, (whole, before, root, rest) => {
      const top = rest.split(/[\\/]/)[1];
      if (top === ".git" || top === ".seamlock") return whole;
      if (!writing && top && !exists(worktree, rest) && exists(project, rest)) return whole;
      return before + (windows && !root.includes("\\") ? slashes(worktree) : worktree) + rest;
    });
  return (event, writing) => {
    const input = event?.input;
    if (!input || typeof input !== "object") return;
    const fixed = { ...input };
    for (const name of ["path", "filePath", "file_path", "workdir", "cwd", "command", "patchText"]) {
      if (typeof input[name] === "string") fixed[name] = correct(input[name], writing);
    }
    if (Object.keys(fixed).some((name) => fixed[name] !== input[name])) event.input = fixed;
  };
}
