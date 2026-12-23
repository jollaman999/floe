class Floe < Formula
  desc "Low-latency, pixel-precise KVM built for high polling rate mice"
  homepage "https://github.com/jollaman999/floe"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.0/floe-macos-aarch64"
      sha256 "32118ddb6b206d1e22f07ba46ba13cc02693cb774202a8c9be6e1362c4f2dcb6"
    end
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.0/floe-macos-x86_64"
      sha256 "c7426d2a57146010fd66975754a1481059d5f1745562ae780fc84cc3585923f5"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.0/floe-linux-x86_64"
      sha256 "cc10e5194c7c648877801e55ddb4db540d3e5ad765d41ce1a3dcd53feaae3f9f"
    end
    on_arm do
      url "https://github.com/jollaman999/floe/releases/download/v0.3.0/floe-linux-aarch64"
      sha256 "e9844418de56a40facf759cc40602ffcdd63ec424a20841a7094e03f9ad731b6"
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
