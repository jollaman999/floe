class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.2/floe-macos-aarch64"
      sha256 "aa7d18e680c970d637ca86f9b937450bbdbdde55d1f2e65daaa6cde796d2a6ff"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.2/floe-macos-x86_64"
      sha256 "10cadaf32248c4d62961cd97bd77b8cb1676ab4cce245bba79d78e79afb829f2"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.2/floe-linux-x86_64"
      sha256 "64449fc77ae0a1387131834f45034002169481c3a0c7ecdf9c32bd6b0b62d4f0"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.2/floe-linux-aarch64"
      sha256 "15a006626aa3321a9c8f247a50445f7f27438dbb4547beacee0ed177e8a699b7"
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
