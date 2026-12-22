class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.0/floe-macos-aarch64"
      sha256 "301fc299e2ab6db56b8fbc6a4fc7e254a62467397d3a380f445a9272576e2443"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.0/floe-macos-x86_64"
      sha256 "3e48d77859c6022c730a9f45c8a558530a3f84f52b2a6460d0cf837c4c0cc5a5"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.0/floe-linux-x86_64"
      sha256 "405a7aeef5b59be16d8eb11bba36b5d62a17c7c232d39e35a03b0a21efcd2065"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.0/floe-linux-aarch64"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000"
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
