class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.4/floe-macos-aarch64"
      sha256 "3e43ddef41993153baef9d7f709830cf028050abd342f9cbc7b0edcd3999ca6d"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.4/floe-macos-x86_64"
      sha256 "adc5a5c44e3f7334a068efebff076db13266166415fbc23cdf939f5c5872f01d"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.4/floe-linux-x86_64"
      sha256 "501eec5e271e8227e0fdc264cc7e1b882087fbdf00eb8c242ec09531d8db67de"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.4.4/floe-linux-aarch64"
      sha256 "7c3133d81c327c05be5c5c14ce2f413a1dac6e9ea434cf054f9f1ed4a60c8101"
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
