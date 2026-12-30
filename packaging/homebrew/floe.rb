class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.3/floe-macos-aarch64"
      sha256 "f682a7e9dddcc8757ae813a437594fa0c3e9a5e2d5e74974b06715073f1f06fd"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.3/floe-macos-x86_64"
      sha256 "18ee37a782f73b66f9a2a191fdd3826bc635c72ee2b011ca33ba8c96539ac506"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.3/floe-linux-x86_64"
      sha256 "75a8a3e26254f8d5fc7199b27c364c726822dfa30653f383704c27858ccedfb3"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.3/floe-linux-aarch64"
      sha256 "799c8757d9f0402d9333b0c9c4178b0df15da2da82aaf6b2bdbacf1d4ec0fe8a"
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
