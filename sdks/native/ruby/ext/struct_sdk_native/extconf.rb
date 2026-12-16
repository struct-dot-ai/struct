# frozen_string_literal: true

require "mkmf"
require "rb_sys/mkmf"

# The crate lives in the shared Cargo workspace, beside the CPython module it shares code with.
create_rust_makefile("struct_sdk_native/struct_sdk_native") do |rust|
  # A leading "./": rb_sys strips one "." or "./" from the front of this path.
  rust.ext_dir = "./../../../native/ruby-ext"
  rust.extra_cargo_args += ["--locked"]
  # `rake test` only. The gem lane's installed check refuses a gem built with it.
  rust.features = ["test-surface"] if ENV["STRUCT_SDK_NATIVE_TEST_SURFACE"] == "1"
end
