"""Writes index.html from template.html and facts read from this repository.

    python3 docs/cyrup-3d/build.py

Crates, dependencies and line counts come from `cargo metadata` and the tracked files. Code excerpts
and links are found by their text, so they follow the code when it moves. If a text is gone, or is no
longer unique, the build stops and names it. Run it on a commit that is on GitHub: links point there.
"""
import json
import os
import subprocess

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
TOP = 'cyrup'
RUN = 'crates/cyrup-agent/src/agent/run/'
SVC = 'crates/cyrup-session-svc/src/'
TOOL = 'crates/cyrup-core/src/tool.rs'
LS = 'crates/cyrup-tools/src/tools/ls.rs'

# Links: name -> (file, text on the line).
LINKS = {
    'accept': (SVC + 'session/run.rs', 'pub async fn prompt_accepted('),
    'loop': (RUN + 'turn.rs', 'async fn run_loop('),
    'ask': (RUN + 'stream.rs', 'async fn stream_assistant('),
    'consume': (RUN + 'stream.rs', "let settled = 'consume: loop {"),
    'before': ('crates/cyrup-ext/src/hooks.rs', 'async fn before_tool_call('),
    'parallel': (RUN + 'tools/exec.rs', 'async fn execute_parallel('),
    'save': (SVC + 'subscriber.rs', '.append_message(core)'),
    'again': (RUN + 'turn.rs', 'while has_more_tools || !pending.is_empty() {'),
    'end': (RUN + 'turn.rs', '            break;\n        }\n        self.emit(AgentEvent::AgentEnd {'),
    'tool': (TOOL, 'pub trait Tool: Send + Sync {'),
}
# Excerpts: lesson -> [(file, pieces)]. A piece is (text on its first line, number of lines).
# Comment lines are dropped. Gaps between pieces show as an ellipsis, and so does the piece GAP.
GAP = None
EXCERPTS = {
    'crates': [('crates/cyrup-agent/Cargo.toml', [('[dependencies]', 4), GAP])],
    'move': [('crates/cyrup-agent/src/loop_fn.rs', [
        ('    let AgentContext {\n        system_prompt,', 5), ('let working_messages = messages.clone();', 2),
        ('messages: messages.into(),', 1), GAP])],
    'arc': [(RUN + 'turn.rs', [('let asst_msg = Arc::new(', 3)])],
    'enum': [(RUN + 'assistant_stream.rs', [('pub(super) enum Step {', 14)]),
             (RUN + 'stream.rs', [('match acc.on_event(e) {', 2), ('Step::Terminal(terminal) =>', 3)])],
    'result': [(LS, [('        if cancel.is_cancelled() {\n            return Err(error::aborted());\n        }\n\n        let input', 8)])],
    'trait': [(TOOL, [('#[async_trait::async_trait]\npub trait Tool: Send', 3),
                      ('    async fn execute(\n        &self,\n        call_id: ToolCallId,', 8)]),
              (LS, [('#[async_trait::async_trait]\nimpl Tool for LsTool {', 5), GAP])],
    'async': [(RUN + 'stream.rs', [("let settled = 'consume: loop {", 7),
                                   ('                }\n            }\n        };\n\n        // Record the level', 3)])],
    'drop': [('crates/cyrup-tools/src/ops/local/guard.rs', [
        ('impl Drop for KillTreeOnDrop {\n    fn drop(&mut self) {\n        if let Some(pgid)', 15)])],
}


def run(*args, cwd=ROOT):
    return subprocess.run(args, cwd=cwd, capture_output=True, text=True, check=True).stdout


def read(path):
    with open(os.path.join(ROOT, path), encoding='utf-8') as f:
        return f.read()


def find(path, text):
    """The 1-based line where `text` starts. It must occur exactly once."""
    src = read(path)
    if src.count(text) != 1:
        raise SystemExit(f'{path}: expected once, found {src.count(text)} times:\n{text}')
    return src[:src.index(text)].count('\n') + 1


def excerpt(path, pieces):
    lines, out, first = read(path).split('\n'), [], None
    for i, piece in enumerate(pieces):
        if i:
            out.append('\u2026')
        if piece is GAP:
            continue
        start = find(path, piece[0])
        first = first or start
        out += [l for l in lines[start - 1:start - 1 + piece[1]] if l.strip() and not l.strip().startswith('//')]
    pad = min(len(l) - len(l.lstrip()) for l in out if l != '\u2026')
    return {'file': path, 'line': first, 'code': '\n'.join(l if l == '\u2026' else l[pad:] for l in out)}


def crates():
    packages = json.loads(run('cargo', 'metadata', '--no-deps', '--format-version', '1', '--locked'))['packages']
    names, out = {p['name'] for p in packages}, {}
    for p in packages:
        folder = os.path.dirname(p['manifest_path'])
        files = [f for f in run('git', 'ls-files', cwd=folder).split('\n') if f.endswith('.rs')]
        lines = 0
        for name in files:
            with open(os.path.join(folder, name), encoding='utf-8', errors='replace') as f:
                lines += sum(1 for _ in f)
        uses = {d['name'] for d in p['dependencies'] if d['name'] in names and d['kind'] is None}
        out[p['name']] = {'files': len(files), 'lines': lines, 'uses': sorted(uses)}

    def level(name):
        return 1 + max((level(u) for u in out[name]['uses']), default=-1)
    for name in out:
        out[name]['level'] = level(name)
    return out


def check(all_crates, template):
    missing = [n for n in all_crates if f"'{n}': [" not in template]
    if missing:
        raise SystemExit(f'describe these crates in INFO, in template.html: {", ".join(missing)}')
    shipped, todo = set(), [TOP]
    while todo:
        name = todo.pop()
        if name not in shipped:
            shipped.add(name)
            todo += all_crates[name]['uses']
    wrong = [n for n in all_crates if (f"'{n}': ['out'" in template) == (n in shipped)]
    if wrong:
        raise SystemExit(f'wrong group in INFO (`out` means not in the program): {", ".join(wrong)}')


template = read(os.path.join(HERE, 'template.html'))
facts = crates()
check(facts, template)
# A link goes to the last line of its text; the lines before it only make it unique.
links = {k: [f, find(f, t) + t.count('\n')] for k, (f, t) in LINKS.items()}
data = {'sha': run('git', 'rev-parse', 'HEAD').strip(), 'crates': facts, 'links': links,
        'code': {k: [excerpt(*e) for e in v] for k, v in EXCERPTS.items()}}
with open(os.path.join(HERE, 'index.html'), 'w', encoding='utf-8', newline='\n') as f:
    f.write(template.replace('/*DATA*/', json.dumps(data, ensure_ascii=False).replace('</', '<\\/')))
