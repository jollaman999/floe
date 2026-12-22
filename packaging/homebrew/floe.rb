class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.2/floe-macos-aarch64"
      sha256 "11fc3496cb275267b2c041f8dfb1f5d310ff0d0bab15f9419905ce3cb306cdb8"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.2/floe-macos-x86_64"
      sha256 "9d910e5e6b0981c1c6613d66ca2a4993018f2a93cf3dfc907a06499dd6de06ab"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.2/floe-linux-x86_64"
      sha256 "ebaa82366bc66c375c0e1958ae122acb7af6be1ed2078a8ba194b149bd0572dc"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.2.2/floe-linux-aarch64"
      sha256 "204fcf2cf0b8126284646180c3c957f020f7887c9ff93703e6b0ad870ee60134"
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
