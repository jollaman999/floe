class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.3/floe-macos-aarch64"
      sha256 "e39422de6e1af1e821cc57ee68a983e9b0e30046f36fdaf8e1df1ef79b6f9da4"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.3/floe-macos-x86_64"
      sha256 "d4de6b2849e8f65bd8f150e6255342839672ce4718af6d9eee9748e90c6ca2b4"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.3/floe-linux-x86_64"
      sha256 "4400dae99c71a63d2928601c06f7ababbc02242df867b6cd8f0757d4e33dd1d8"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.3/floe-linux-aarch64"
      sha256 "3beecf550f93ec05c3fd1293c2d67894920db324c72b62fd9818fdf67eb5f001"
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
