#!/usr/bin/env ruby
# frozen_string_literal: true

# Check the documentation boundaries that previously drifted away from the
# implementation. This deliberately validates ownership and inventories; prose
# semantics remain a review responsibility.

require "set"

root = File.expand_path(ARGV.fetch(0, File.join(__dir__, "../..")))
failures = []

read = lambda do |relative|
  path = File.join(root, relative)
  unless File.file?(path)
    failures << "missing #{relative}"
    next ""
  end
  File.read(path, encoding: Encoding::UTF_8)
end

overview = read.call("document/01-overview.md")

def enum_variants(source, enum_name)
  lines = source.lines
  start = lines.index { |line| line.match?(/^pub enum #{Regexp.escape(enum_name)} \{$/) }
  return [] unless start

  variants = []
  hidden = false
  lines[(start + 1)..].each do |line|
    break if line == "}\n"

    hidden = true if line.start_with?("    #[command(") && line.include?("hide = true")
    match = line.match(/^    ([A-Z][A-Za-z0-9]*)(?:\s*\{|,)\s*$/)
    next unless match

    variants << [match[1], hidden]
    hidden = false
  end
  variants
end

def kebab_case(name)
  name.gsub(/([a-z0-9])([A-Z])/, '\\1-\\2').downcase
end

cli_source = read.call("crates/cli/src/cli/mod.rs")
command_groups = {
  "Command" => "usagi",
  "DaemonCommand" => "usagi daemon",
  "SessionCommand" => "usagi session"
}
expected_commands = ["usagi"]
command_groups.each do |enum_name, prefix|
  variants = enum_variants(cli_source, enum_name)
  failures << "cannot read public variants from #{enum_name}" if variants.empty?
  variants.reject { |_, hidden| hidden }.each do |name, _|
    expected_commands << "#{prefix} #{kebab_case(name)}"
  end
end

def documented_command(code_span)
  parts = code_span.split
  return nil unless parts.first == "usagi"
  return "usagi" if parts.length == 1 || parts[1].start_with?("-", "<", "[")

  command = parts.first(2)
  if %w[daemon session].include?(parts[1]) && parts[2] && !parts[2].start_with?("-", "<", "[")
    command << parts[2]
  end
  command.join(" ")
end

entry_surface = overview[/^## 入口面\n(.*?)(?=^## )/m, 1].to_s
documented_code_spans = entry_surface.lines.flat_map do |line|
  first_cell = line[/^\|\s*(.*?)\s+\|/, 1]
  first_cell ? first_cell.scan(/`([^`]+)`/).flatten : []
end
documented_commands = documented_code_spans.map do |code_span|
  documented_command(code_span)
end.compact.to_set
expected_commands = expected_commands.to_set
allowed_documented_aliases = Set["usagi hop"]

(expected_commands - documented_commands).sort.each do |command|
  failures << "document/01-overview.md is missing public CLI command `#{command}`"
end
(documented_commands - expected_commands - allowed_documented_aliases).sort.each do |command|
  failures << "document/01-overview.md documents unknown public CLI command `#{command}`"
end

cargo = read.call("Cargo.toml")
workspace_dependencies = cargo[/^\[workspace\.dependencies\]\n(.*?)(?=^\[)/m, 1].to_s
  .lines
  .map { |line| line[/^([A-Za-z0-9_-]+)\s*=/, 1] }
  .compact
  .reject { |name| name.start_with?("usagi-") }
  .to_set
conventions = read.call("document/06-conventions.md")
dependency_section = conventions[/^## 依存クレート\n(.*?)(?=^## )/m, 1].to_s
documented_dependencies = dependency_section.lines.map do |line|
  line[/^\|\s*`([^`]+)`\s*\|/, 1]
end.compact.to_set
(workspace_dependencies - documented_dependencies).sort.each do |dependency|
  failures << "document/06-conventions.md is missing workspace dependency `#{dependency}`"
end
(documented_dependencies - workspace_dependencies).sort.each do |dependency|
  failures << "document/06-conventions.md documents stale workspace dependency `#{dependency}`"
end

numbered_docs = Dir.glob(File.join(root, "document/[0-9][0-9]-*.md")).sort
index = read.call("document/README.md")
numbered_docs.each_with_index do |path, position|
  basename = File.basename(path)
  content = File.read(path, encoding: Encoding::UTF_8)
  failures << "document/README.md does not list #{basename}" unless index.include?("(#{basename})")
  contents_labels = content[/^## 目次\n(.*?)(?=^## )/m, 1].to_s.lines.map do |line|
    line[/^- \[(.*?)\]/, 1]
  end.compact
  body_headings = content.lines.map do |line|
    line[/^## (.+)$/, 1]
  end.compact.reject { |heading| heading == "目次" }
  unless contents_labels == body_headings
    failures << "#{basename} top-level contents do not match body heading order"
  end
  if content.match?(/\]\(proposals\/[^)]+\)\s*が正本/)
    failures << "#{basename} makes proposal history the current specification authority"
  end
  if content.lines.length > 300 && !content.include?("## この文書の読み方")
    failures << "#{basename} exceeds 300 lines without a reading map"
  end

  if position.positive?
    previous = File.basename(numbered_docs[position - 1])
    failures << "#{basename} breadcrumb is missing previous document #{previous}" unless content.lines.first(8).join.include?("(#{previous})")
  end
  if position < numbered_docs.length - 1
    following = File.basename(numbered_docs[position + 1])
    failures << "#{basename} breadcrumb is missing next document #{following}" unless content.lines.first(8).join.include?("(#{following})")
  end
end

terminal_input_source = read.call("crates/tui/src/usecase/terminal_input.rs")
tui_spec = read.call("document/03-tui.md")
root_readme = read.call("README.md")
keybinding_spec = read.call("document/11-keybindings.md")

shortcut_catalog = terminal_input_source[/const PREFIX_SHORTCUTS:.*?= &\[(.*?)^\];/m, 1].to_s
implemented_shortcut_actions = shortcut_catalog.scan(/LiveTerminalAction::([A-Z][A-Za-z0-9]*)/)
  .flatten.to_set
runtime_shortcut_pairs = shortcut_catalog.scan(
  /prefix_shortcut!\(\s*KeyCode::(?:Char\('([^']+)'\)|([A-Za-z]+)).*?=>\s*LiveTerminalAction::([A-Z][A-Za-z0-9]*)/m
).each_with_object(Set.new) do |(character, named_key, action), pairs|
  key = character || {
    "Up" => "↑",
    "Down" => "↓",
    "End" => "End"
  }[named_key]
  if key
    pairs << [key, action]
  else
    failures << "cannot project executable leader key #{named_key.inspect} into documentation"
  end
end
workspace_key_table = keybinding_spec[/^## workspace 共通コマンド\n(.*?)(?=^## )/m, 1].to_s
documented_shortcut_pairs = []
documented_shortcut_actions = workspace_key_table.lines.each_with_object([]) do |line, actions|
  cells = line.split("|").map(&:strip)
  next unless cells.fetch(1, "").start_with?("`Ctrl-O")

  action = cells.fetch(2, "")[/^([A-Z][A-Za-z0-9]*)$/, 1]
  next unless action

  actions << action
  input = cells.fetch(1)
  range = input.match(/`Ctrl-O ([1-9])`\s*…\s*`([1-9])`/)
  keys = if range
           (range[1].to_i..range[2].to_i).map(&:to_s)
         else
           input.scan(/`Ctrl-O ([^`]+)`/).flatten
         end
  keys.each { |key| documented_shortcut_pairs << [key, action] }
end.to_set
failures << "cannot extract executable leader shortcuts from terminal_input.rs" if implemented_shortcut_actions.empty?
(implemented_shortcut_actions - documented_shortcut_actions).sort.each do |action|
  failures << "document/11-keybindings.md is missing implemented leader action #{action}"
end
(documented_shortcut_actions - implemented_shortcut_actions).sort.each do |action|
  failures << "document/11-keybindings.md documents stale leader action #{action}"
end
documented_shortcut_pair_set = documented_shortcut_pairs.to_set
if documented_shortcut_pair_set.length != documented_shortcut_pairs.length
  failures << "document/11-keybindings.md contains duplicate leader shortcut rows"
end
(runtime_shortcut_pairs - documented_shortcut_pair_set).sort.each do |key, action|
  failures << "document/11-keybindings.md is missing implemented leader shortcut `Ctrl-O #{key}` (#{action})"
end
(documented_shortcut_pair_set - runtime_shortcut_pairs).sort.each do |key, action|
  failures << "document/11-keybindings.md documents stale leader shortcut `Ctrl-O #{key}` (#{action})"
end

{
  "README.md" => root_readme,
  "document/03-tui.md" => tui_spec
}.each do |path, content|
  if content.lines.any? { |line| line.start_with?("|") && line.include?("Ctrl-O") }
    failures << "#{path} duplicates the leader shortcut table owned by document/11-keybindings.md"
  end
end

role_catalog = read.call("crates/core/src/infrastructure/role_catalog.rs")
role_spec = read.call("document/10-session-roles.md")
orchestration_guide = read.call("crates/cli/src/mcp/guides/orchestration.md")
catalog_body = role_catalog[/^fn builtin_definitions\(\).*?^\}/m].to_s
# Parse calls separately so a malformed entry cannot borrow the next role's policy.
role_calls = catalog_body.split(/\bbuilt_in_role\(/).drop(1)
builtins = role_calls.filter_map do |call|
  call.match(/\A\s*"([^"]+)".*?RoleScope::(\w+),.*?&\[([^\]]*)\],\s*(\d+),\s*\)/m)&.captures
end
if builtins.empty? || builtins.size != role_calls.size
  failures << "cannot extract built-in roles from builtin_definitions"
end

catalog_spec = role_spec[/^## catalog\n(.*?)(?=^##)/m, 1].to_s
role_table = catalog_spec[/^\| role \| scope \|.*\n\|[-:| ]+\n((?:\|.*\n)+)/, 1].to_s
documented_roles = {}
role_table.each_line do |line|
  role, scope, purpose, children = line.split("|").drop(1).map(&:strip)
  failures << "document/10-session-roles.md duplicates role #{role}" if documented_roles.key?(role)
  failures << "document/10-session-roles.md is missing purpose of #{role}" if purpose.to_s.empty?
  documented_roles[role] = [scope, children == "—" ? [] : children&.split(/\s*\/\s*/)&.sort]
end
role_summary = root_readme.lines.find { |line| line.start_with?("| [ロール](document/10-session-roles.md#catalog) |") }.to_s
builtins.each do |role, scope, children, depth|
  expected_children = children.scan(/"([^"]+)"/).flatten.sort
  unless role_summary.match?(/\b#{Regexp.escape(role.capitalize)}\b/)
    failures << "README.md is missing built-in role #{role}"
  end
  if !documented_roles.key?(role)
    failures << "document/10-session-roles.md is missing built-in role #{role}"
  elsif documented_roles[role] != [scope.downcase, expected_children]
    failures << "document/10-session-roles.md has incorrect scope or children for #{role}"
  end
  unless catalog_spec[/`max_depth` は (\d+)/, 1] == depth
    failures << "document/10-session-roles.md does not reflect built-in max_depth for #{role}"
  end
end
(documented_roles.keys - builtins.map(&:first)).each do |role|
  failures << "document/10-session-roles.md documents stale built-in role #{role}"
end
built_in_concurrency = role_catalog[/^fn built_in_role\(.*?max_concurrency:\s*(\d+),/m, 1]
unless built_in_concurrency && catalog_spec[/`max_concurrency` は (\d+)/, 1] == built_in_concurrency
  failures << "document/10-session-roles.md does not reflect built-in max_concurrency"
end
unless orchestration_guide.include?("Director → Manager → Worker") && orchestration_guide.include?("Reviewer")
  failures << "orchestration guide is missing the delegation path or Reviewer"
end

rust_sources = [
  *Dir.glob(File.join(root, "src/**/*.rs")),
  *Dir.glob(File.join(root, "crates/**/*.rs"))
]
rust_sources.each do |path|
  File.read(path, encoding: Encoding::UTF_8).scan(%r{document/[A-Za-z0-9_./-]+\.md}).uniq.each do |reference|
    next if File.file?(File.join(root, reference))

    failures << "#{path.delete_prefix("#{root}/")} references missing documentation #{reference}"
  end
end

proposal_index = read.call("document/proposals/README.md")
proposal_files = Dir.glob(File.join(root, "document/proposals/[0-9][0-9]-*.md")).sort
proposal_files.each do |path|
  basename = File.basename(path)
  content = File.read(path, encoding: Encoding::UTF_8)
  failures << "document/proposals/README.md does not list #{basename}" unless proposal_index.include?("(#{basename})")
  failures << "#{basename} is missing a machine-visible history status" unless content.lines.first(10).join.include?("> **Status:**")
  baseline = content.lines.first(10).join[/^> \*\*Baseline:\*\*(.*)$/m, 1]
  failures << "#{basename} is missing a machine-visible history baseline" unless baseline
  if baseline && !baseline.match?(/commit `[0-9a-f]{40}`（\d{4}-\d{2}-\d{2}）/)
    failures << "#{basename} history baseline is missing an exact origin commit and date"
  end
end
failures << "document/proposals/README.md must explain the reserved proposal number 06" unless proposal_index.match?(/(?:#|番号)\s*0?6|`06`/)

agents_index = read.call(".agents/README.md")
Dir.glob(File.join(root, ".agents/designs/*.md")).sort.each do |path|
  basename = File.basename(path)
  content = File.read(path, encoding: Encoding::UTF_8)
  failures << ".agents/README.md does not list designs/#{basename}" unless agents_index.include?("(./designs/#{basename})")
  failures << "#{path.delete_prefix("#{root}/")} is missing a machine-visible history status" unless content.lines.first(10).join.include?("> **Status:**")
  baseline = content.lines.first(10).join[/^> \*\*Baseline:\*\*(.*)$/m, 1]
  failures << "#{path.delete_prefix("#{root}/")} is missing a machine-visible history baseline" unless baseline
  if baseline && !baseline.match?(/commit `[0-9a-f]{40}`（\d{4}-\d{2}-\d{2}）/)
    failures << "#{path.delete_prefix("#{root}/")} history baseline is missing an exact origin commit and date"
  end
end

current_markdown = [
  File.join(root, "README.md"),
  *numbered_docs,
  *Dir.glob(File.join(root, ".agents/*.md")),
  File.join(root, "crates/cli/src/mcp/guides/orchestration.md")
].uniq
{
  "usagi <path>" => "legacy positional workspace entry",
  "usagi launch <path>" => "nonexistent workspace launch command",
  "usagi issue " => "nonexistent issue CLI"
}.each do |token, description|
  current_markdown.each do |path|
    next unless File.file?(path)
    next unless File.read(path, encoding: Encoding::UTF_8).include?(token)

    failures << "#{path.delete_prefix("#{root}/")} contains #{description}: #{token}"
  end
end

{
  "usagi <path>" => "legacy positional workspace entry",
  "usagi launch <path>" => "nonexistent workspace launch command",
  "usagi issue " => "nonexistent issue CLI"
}.each do |token, description|
  rust_sources.each do |path|
    next unless File.read(path, encoding: Encoding::UTF_8).include?(token)

    failures << "#{path.delete_prefix("#{root}/")} contains #{description}: #{token}"
  end
end

delegate_source = read.call("crates/cli/src/mcp/tools/session.rs")
delegate_block = delegate_source[/pub struct SessionDelegateBrief;(.*?)(?=^pub struct |\z)/m, 1].to_s
delegate_schema = delegate_block[/fn input_schema\(&self\).*?r#"(.*?)"#/m, 1].to_s
guide = read.call("crates/cli/src/mcp/guides/orchestration.md")
schema_accepts_existing_id = delegate_schema.include?('"id"')
guide_rejects_existing_id = guide.include?("既存 agent の `id` は指定できない")
descriptor_rejects_existing_id = delegate_block.include?("既存 agent の id は指定できない")
if !schema_accepts_existing_id && !guide_rejects_existing_id
  failures << "orchestration guide does not explain that session_delegate_brief rejects an existing agent id"
end
if !schema_accepts_existing_id && !descriptor_rejects_existing_id
  failures << "session_delegate_brief descriptor does not explain that its schema rejects an existing agent id"
end
if schema_accepts_existing_id && guide_rejects_existing_id
  failures << "orchestration guide rejects an existing agent id that the session_delegate_brief schema accepts"
end
if schema_accepts_existing_id && descriptor_rejects_existing_id
  failures << "session_delegate_brief descriptor rejects an existing agent id that its schema accepts"
end

create_block = delegate_source[/pub struct SessionCreate;(.*?)(?=^pub struct |\z)/m, 1].to_s
unless create_block.include?("worktree 作成と lifecycle store 更新が完了してから応答する")
  failures << "session_create descriptor must state that worktree and lifecycle completion precede its response"
end
unless guide.include?("store の更新は daemon 内で同期的に完了してから応答する")
  failures << "orchestration guide must state that session_create completes synchronously"
end

if failures.empty?
  puts "docs-ssot-lint: ok (#{numbered_docs.length} current specs, #{proposal_files.length} proposals, #{workspace_dependencies.length} dependencies)"
  exit 0
end

warn "docs-ssot-lint: #{failures.length} problem(s)"
failures.each { |failure| warn "- #{failure}" }
exit 1
