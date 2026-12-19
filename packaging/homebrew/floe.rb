class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.1.2/floe-macos-aarch64"
      sha256 "c1d24d288a43d5d7754c1eecbd5424bb61da0380b768534195ccec7763794956"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.1.2/floe-macos-x86_64"
      sha256 "5ec6addd33b3891654ead1081737a49e6cd1c22c02657832a1c5ed4b181a0d30"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.1.2/floe-linux-x86_64"
      sha256 "d6f60dbe7ac74fc01c860e334d5ab6dede321f8dfc900743ab83372d464f7326"
    end
  end

  def install
    binary = if OS.mac?
      Hardware::CPU.arm? ? "floe-macos-aarch64" : "floe-macos-x86_64"
    else
      "floe-linux-x86_64"
    end
    bin.install binary => "floe"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/floe --version")
  end
end
