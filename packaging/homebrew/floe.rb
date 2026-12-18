class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  version "0.1.1"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.1.1/floe-macos-aarch64"
      sha256 "ec1ad4b3b1ebe26058810e2941cf6433b486a86f615892cb3877d2c664fb5c64"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.1.1/floe-macos-x86_64"
      sha256 "768157f646396b0eed99be25a155dc97c53f550f1c53aa882bf248bd4dd9fc35"
    end
  end

  def install
    binary = Hardware::CPU.arm? ? "floe-macos-aarch64" : "floe-macos-x86_64"
    bin.install binary => "floe"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/floe --version")
  end
end
