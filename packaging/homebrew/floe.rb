class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.1/floe-macos-aarch64"
      sha256 "f90df0154d19d1f3226ec695e22e68ca428db28bf085f36a6fb74bc7470b4aed"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.1/floe-macos-x86_64"
      sha256 "11e6a1995776b7fd63cedb2d6103c7456c437ea0667f46c5e9bb5f67c965c1a3"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.1/floe-linux-x86_64"
      sha256 "cc3edbd937d6dc7872037389da1dd22f2cc38f1e70714bff2c852ce21cf73578"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.1/floe-linux-aarch64"
      sha256 "7467c129958670396e813891de4605e720326889ebebe486cbf7bf7a11841ee9"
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
