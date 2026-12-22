require "json"
require "tempfile"
require "yaml"

# Wrangler resolves assets.directory relative to its JSON configuration file.
Dir.chdir(__dir__) do
  Tempfile.create(["wrangler-", ".json"], ".") do |config|
    config.write(JSON.generate(YAML.safe_load_file("wrangler.yaml")))
    config.close
    system("wrangler", *ARGV, "--config", config.path, exception: true)
  end
end
