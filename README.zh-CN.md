# mote

**每条命令单开一台虚拟机，代价大约 7 毫秒。**

[English](README.md)

[![ci](https://github.com/ayerisiehaitzon-arch/mote/actions/workflows/ci.yml/badge.svg)](https://github.com/ayerisiehaitzon-arch/mote/actions/workflows/ci.yml)

mote 用来跑你信不过的代码，比如 AI agent 刚写出来的那些。它给每条命令开一台硬件隔离的虚拟机，命令跑完就把整台机器扔掉。

```console
$ mote run -- python3 -c 'print("这台虚拟机 20 毫秒前还不存在")'
这台虚拟机 20 毫秒前还不存在

$ mote run --root -- sh -c 'rm -rf /* 2>/dev/null; echo "我还在"'
我还在

$ mote run -f analyse.py -f data.csv -g report.txt -- python3 analyse.py
```

- **轻。** 整个程序是一个 0.5MB 左右的文件，大约 1600 行 Rust，用不着 Docker，也用不着常驻的后台服务。每个沙箱自己只占大约 1MB 内存（跑 Python 时约 6MB）。
- **快。** 从发出命令到拿到结果大约 7 毫秒，和 [bubblewrap](https://github.com/containers/bubblewrap) 这种根本不开虚拟机的沙箱相差不到 1 毫秒。在桌面 CPU 上每秒能开一千多个。
- **安全。** 隔离靠的是真正的硬件虚拟机（KVM）。沙箱里网卡、硬盘和共享文件夹一概不存在，它能对宿主做的事只有一件，就是往一个端口写一个数。

## 实测

测的是整个进程从启动到返回的时间，各跑 100 次。机器是 AMD Ryzen AI Max+ 395，系统是 WSL2，也就是虚拟机里再开虚拟机，直接装在 Linux 上开销会更小一些（这一点还没有实测）。

| | 中位数 | 95 分位 |
|---|---|---|
| **mote** 运行 `true` | 6.6 ms | 7.5 ms |
| **mote** 运行 `python3 -c 1` | 24.3 ms | 32.9 ms |
| bubblewrap 运行 `true`（不开虚拟机，和宿主共用内核） | 5.9 ms | 6.8 ms |
| 不用沙箱运行 `true` | 0.7 ms | 1.1 ms |
| 不用沙箱运行 `python3 -c 1` | 13.7 ms | 15.8 ms |

想看自己机器上的数字，运行 `python3 bench/bench.py`。

## 原理

虚拟机开机很慢，所以 mote 只开一次机。`mote snapshot` 启动一个极小的 Linux，等它闲下来以后把内存和 CPU 状态存到硬盘上，整个过程大约一秒。之后每次 `mote run` 都从这份存档复制出一台已经开好机的虚拟机，各个副本共享同一份内存，谁改了哪一页，才单独给它复制哪一页。

要让副本又快又安全，还得处理三件事：

- **提前备好内存。** 做快照的时候会先试跑一次，记下 shell 命令和 Python 脚本分别用到了哪些内存页。以后的副本开跑前就把这些页准备好，省得运行中停下来几千次去要。
- **重新播种随机数。** 副本的内存完全一样，随机数发生器的状态也一样，放着不管的话，两个沙箱会生成相同的“随机”密钥。所以每个副本开跑前都会从宿主拿一份新的随机种子。
- **先交结果，后做清理。** 销毁一台虚拟机比跑大多数命令还费时间，因此 mote 一拿到结果就返回，清理放在后台做。

## 安全

假设沙箱里的代码是恶意的，并且已经拿到了最高权限，它和你的电脑之间还隔着这几层：

1. **硬件虚拟化。** 代码跑在它自己的内核上。就算它利用内核漏洞提了权，拿到的也只是一台马上要被删掉的虚拟机。
2. **能下手的地方极少。** mote 不模拟任何硬件，网卡、硬盘、PCI、USB 都不存在。宿主这边读取沙箱输入的代码只有一个很短的函数（[`src/run.rs`](src/run.rs)）。
3. **宿主进程也上了锁。** 驱动虚拟机的那个进程受 seccomp 白名单限制，打开文件、联网和启动程序都会让它当场被杀掉。开跑之前它会关掉继承来的文件句柄，抹掉环境变量，给自己的内存设上限，如果原本是 root 也会放弃权限（[`src/jail.rs`](src/jail.rs)）。
4. **默认低权限。** 在虚拟机里面，你的命令是以普通用户身份运行的，除非你加了 `--root`。

这些都有测试（[`tests/test.sh`](tests/test.sh)），其中有一个[攻击程序](tests/hostile.c)会在虚拟机里拿到最高权限，然后朝宿主乱发数据。

**防不住的情况：** KVM 或 CPU 本身的漏洞，包括侧信道攻击。另外项目刚发布，还没有经过外部的安全审计。

## 安装

需要 x86-64 的 Linux，并且有 `/dev/kvm`。Windows 11 用户在 WSL2 里装就行，不用额外设置。

```bash
sudo apt install build-essential flex bison bc libelf-dev libssl-dev cpio xz-utils curl
curl -sSf https://sh.rustup.rs | sh && rustup target add x86_64-unknown-linux-musl

git clone https://github.com/ayerisiehaitzon-arch/mote && cd mote
./scripts/build.sh                       # 要几分钟，大部分时间在编译客户机内核
sudo install dist/mote /usr/local/bin/
```

## 用法

```
mote run [选项] [--] 命令 [参数...]

  -t, --timeout 秒        超时就杀掉沙箱                  [默认 30]
  -i, --stdin             把标准输入传给命令
  -f, --file 本机文件[:名字]  把文件复制进沙箱（可重复）
  -g, --get 名字[:本机路径]   命令结束后把文件复制出来（可重复）
  -e, --env 名=值          设置环境变量（可重复）
      --root              在沙箱里以 root 身份运行
      --max-output MiB    沙箱最多能传回多少数据          [默认 16]
      --snapshot 目录      [默认 $MOTE_SNAPSHOT 或 ~/.mote/snapshot]
      --time              显示总耗时
```

退出码就是命令自己的退出码，超时返回 `124`，mote 本身出错返回 `125`。

在程序里调用它不需要任何 SDK：

```python
import subprocess

result = subprocess.run(
    ["mote", "run", "-t", "5", "-i", "python3"],
    input=untrusted_code, capture_output=True, text=True,
)
```

### 给沙箱装软件

沙箱不联网，所以要用的东西得提前装进镜像：

```bash
sudo MOTE_PACKAGES="python3 py3-numpy nodejs git" ./scripts/build-rootfs.sh
mote snapshot --kernel dist/vmlinux --rootfs dist/rootfs.cpio --mem 512 \
    --warm node='node -e 1'      # 可选，让 mote run node 启动得更快
```

软件包来自 [Alpine Linux](https://pkgs.alpinelinux.org/packages)。

## 限制

- 沙箱不能联网，这是故意的。
- 只支持 x86-64 的 Linux 宿主，每个沙箱一个虚拟 CPU。
- 快照只能在生成它的那台机器上用。
- 副本的随机数各不相同，但内核开机时定下的东西（比如栈保护值）是一样的。副本之间本来就互相够不着，如果你的场景仍然在意这一点，就给互不信任的各方分别做快照。
- 文件是经由内存传递的，不适合搬几个 GB 的数据。

## 许可证

[Apache-2.0](LICENSE)。你构建出来的客户机镜像里包含 Linux 内核（GPL-2.0）和 Alpine 软件包，它们各有自己的许可证。
