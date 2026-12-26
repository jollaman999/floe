class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.4/floe-macos-aarch64"
      sha256 "12a018e3ce93e9adc17ec522893a5ff27679e2d3e6c2acfa72f1360075de25d3"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.4/floe-macos-x86_64"
      sha256 "c48a9a640dc0d5fdc94004acacca42196fae83cdbe1f964ee42d4ce703925515"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.4/floe-linux-x86_64"
      sha256 "700870516362cd0167b4bbfc1bfdc6d477fa31a11134026b0a527f78937eb63b"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.4/floe-linux-aarch64"
      sha256 "c2d017f52ea09843701fcebd62b7a0be2a97fc23fc950ac0953a46e7f7891688"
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
