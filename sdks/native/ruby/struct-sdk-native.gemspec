# frozen_string_literal: true

require_relative "lib/struct_sdk_native/version"

# struct-sdk depends on this gem. The generic gem (platform `ruby`) carries no extension and
# accepts any Ruby struct-sdk may support, so it installs wherever no platform gem fits and the app
# runs without prepared Observations. Platform gems carry the precompiled extension for each supported Ruby
# minor, and rake-compiler bounds their Ruby versions to those minors; the Rakefile builds them from
# `../native/ruby-ext`. Neither ever compiles on a customer's machine.
Gem::Specification.new do |spec|
  spec.name = "struct-sdk-native"
  spec.version = StructSDK::Native::VERSION
  spec.summary = "Native Observations core for struct-sdk"
  spec.description = "Reads, encodes and delivers struct-sdk's Observation records with Struct's shared Rust core."
  spec.authors = ["Struct"]
  spec.homepage = "https://struct.ai"
  spec.license = "MIT"
  spec.metadata = {
    "bug_tracker_uri" => "https://struct.ai/help",
    "documentation_uri" => "https://docs.struct.ai"
  }
  spec.required_ruby_version = [">= 3.3", "< 4.1"]
  spec.files = Dir["lib/**/*.rb", "README.md", "LICENSE", "THIRD_PARTY_NOTICES.txt"]
  spec.require_paths = ["lib"]
end
