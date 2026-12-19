class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.1.3/floe-macos-aarch64"
      sha256 "f50be406a69fe164e18dc3b45904db6c2f949672499237ae09883fec9e916d39"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.1.3/floe-macos-x86_64"
      sha256 "2105f765a76bfba6f4847d34cc8f9e337d31d3ff39071ef6e2af89b0aa78be53"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.1.3/floe-linux-x86_64"
      sha256 "141ec5180bed31c0580e87200505ff6c7e403b235716546711f5e99df199591e"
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
