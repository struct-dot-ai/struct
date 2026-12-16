# frozen_string_literal: true

require_relative "struct_sdk_native/version"

module StructSDK
  # Requiring this file loads no native code. `StructSDK::Native.extension` loads the
  # precompiled extension for the running Ruby minor and returns this module, or nil when this
  # is the generic gem or the extension cannot load here.
  module Native
    LOAD = Mutex.new
    private_constant :LOAD

    def self.extension
      LOAD.synchronize do
        return @extension if defined?(@extension)

        @extension = load_extension
      end
    end

    def self.load_extension
      minor = RUBY_VERSION[/\A\d+\.\d+/]
      [File.join(__dir__, "struct_sdk_native", minor, "struct_sdk_native"),
       File.join(__dir__, "struct_sdk_native", "struct_sdk_native")].each do |path|
        next unless Dir.glob("#{path}.{so,bundle}").any?

        require path
        return const_defined?(:INTERFACE, false) ? self : nil
      end
      nil
    rescue LoadError, StandardError
      nil
    end
    private_class_method :load_extension
  end
end
