class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.1/floe-macos-aarch64"
      sha256 "499d39fd75a3744ea3f3d4c3af02fe9742568aa9ae460cf80b3474105af4f291"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.1/floe-macos-x86_64"
      sha256 "0aed4a8c2ed1e6cca0a0c951cb8acf0c844edae4f23758078fd531cf26a63d19"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.1/floe-linux-x86_64"
      sha256 "5b521be30ba28dc323b8f4db25b0e5fa830c44e39808435a7bffba802e54f756"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.1/floe-linux-aarch64"
      sha256 "4a492501e3d62af370cf5862df5d2bd11d0d855022b2afed716c0d86b4a64a16"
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
