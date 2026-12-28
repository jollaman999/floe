class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.0/floe-macos-aarch64"
      sha256 "dc99062ecc5308da74bd3d834f4d9f994cab48f8dfdfbb9f78d88dc2154e856e"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.0/floe-macos-x86_64"
      sha256 "771f73f962319614469fa012274ada4423e7bdfd414bf57555ca1cc54ad7a02c"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.0/floe-linux-x86_64"
      sha256 "1871e2ab719be623ea859888802e850a73e9126f2eb909553dce629f8fc08714"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.0/floe-linux-aarch64"
      sha256 "49ebe7abfe15824384152b9e19da005498bbb3e12eda70de19be9d0cf6c034e5"
    end
  end

  def install
    binary = if OS.mac?
      Hardware::CPU.arm? ? "floe-macos-aarch64" : "floe-macos-x86_64"
    else
      Hardware::CPU.arm? ? "floe-linux-aarch64" : "floe-linux-x86_64"
    end
    bin.install binary => "floe"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/floe --version")
  end
end
