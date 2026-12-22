class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.1/floe-macos-aarch64"
      sha256 "034076e3cea9a0752090cb9c177350defc51236414d9a5c0e699f018ce06b4aa"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.1/floe-macos-x86_64"
      sha256 "0755cc33e540d4fd164f62a2942a536c3079cf354e04824de65566198dc4970b"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.1/floe-linux-x86_64"
      sha256 "5acbd20bb292e111f9030dc222d6f4eeff1701760e5341ec4dfb6dbf9af4e805"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.1/floe-linux-aarch64"
      sha256 "8afe3902c868e8281ca2538f2029140c1650a4d639d4b291a056ab788c0ec87b"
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
