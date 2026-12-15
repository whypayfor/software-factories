# 02 — AWS compute options for agent computers (ephemeral and persistent)

*Research date: 2026-12-15. EC2 on-demand prices come from AWS's own public price feed, published 2026-12-14 (us-east-1, Linux). Other prices come from AWS pricing pages and docs fetched on 2026-12-15 unless a source says otherwise. Spot prices are point-in-time snapshots from a third-party tracker; they move daily. Anything not confirmed against a primary AWS source is marked **(unverified)**. Companion report: [01 — Self-hosted sandbox runtimes](./01-self-hosted-sandbox-runtimes.md), which covers the Firecracker/gVisor engineering referred to below.*

Scope: the **AWS** infrastructure backend, running in our account or in the customer's account (BYOC). We need:
- **Ephemeral computers:** one per agent task, fast start, 5–60 min, bursty CPU, lots of idle LLM wait.
- **Persistent computers:** dev boxes whose disk survives stop/start, ideally with snapshot, fork and pause/resume so idle boxes cost about nothing.

Workloads are untrusted LLM-driven code: shell, package installs, `docker build`, headless browsers, sometimes 4–16 GB RAM. We want both x86_64 and arm64.

---

## 0. What did the owner test? ("AWS Lambda micro VMs")

Almost certainly **AWS Lambda MicroVMs**, a product with exactly that name. It launched GA on **2026-06-22** ([What's New](https://aws.amazon.com/about-aws/whats-new/2026/06/aws-lambda-microvms/), [AWS News Blog](https://aws.amazon.com/blogs/aws/run-isolated-sandboxes-with-full-lifecycle-control-aws-lambda-introduces-microvms/), [Compute Blog](https://aws.amazon.com/blogs/compute/announcing-lambda-microvms-serverless-compute-environments-with-vm-level-isolation-and-near-instant-startup/)).

- It is a **separate resource from Lambda Functions**, with its own API: `create-microvm-image`, `run-microvm`, `suspend-microvm`, `resume-microvm`, `terminate-microvm`, `create-microvm-auth-token`.
- You get one Firecracker VM per user, session or job. It launches from a pre-initialised memory+disk snapshot, gets its own HTTPS endpoint, and can suspend and resume with memory and disk intact for **up to 8 hours total**.
- AWS publishes a reference sample: "one MicroVM per Claude session" ([aws-samples](https://github.com/aws-samples/sample-multi-tenant-ai-agents-on-lambda-microvm)).

Other AWS products that also use "microVM" and could be confused with it:

| Candidate | What it is | Likely what owner tested? |
|---|---|---|
| **Lambda MicroVMs** (GA 2026-06-22) | Firecracker VM per session, snapshot launch, suspend/resume, HTTPS endpoint, root, Docker inside, 8 h max. arm64 at launch; **x86_64 added early Nov 2026** (the [quotas page](https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html) now lists both; secondary sources date it Nov 5 or Nov 11). | **Yes (high confidence)** |
| Lambda Functions ("Event Functions") | Classic Lambda. Firecracker under the hood, but you never control a VM. 30-min timeout since 2026-11-19, 10 GB RAM, no root, no Docker. | Unlikely |
| Lambda SnapStart | Init-snapshot optimisation for Java, Python and .NET *functions*. Not a sandbox product. | No |
| Lambda Managed Instances (re:Invent 2025) | Lambda functions run on EC2 instances in your account; EC2 price + 15% fee. Multi-concurrent environments, not per-tenant isolation. | No |
| Lambda Web Functions (2026-10-12) | HTTP-server-style functions, Node 24 only, 2 vCPU/2 GB. | No |
| Durable functions + MicroVMs (dev preview 2026-11-25) | Orchestration layer that starts and drives MicroVMs with checkpointed steps ([recap](https://speakerdeck.com/0air/re-invent-2026-no-jizen-appudeto-o-kyacchi-appu-suru-shiryou)). | Possibly, as an add-on |
| Bedrock **AgentCore Runtime** (microVMs) | Managed agent hosting with one microVM per session, 8 h max, consumption billing. No containers inside **(per secondary source)**. | Possible but less likely |
| AgentCore **Code Interpreter / Browser** | Managed sandboxes (2 vCPU/8 GB and 1 vCPU/4 GB, 10 GB disk). | Possible if they only ran code snippets |
| **AWS Nitro Sandboxes** (2026-11-09) | Hardware-isolated VM per EKS pod, ECS task or small EC2-hosted VM on *ordinary* instances, no extra charge. Not a serverless product. | No |

**Action:** confirm with the owner that they used *Lambda console → MicroVMs* (or `aws lambda run-microvm`). The rest of this report assumes they did.

---

## 1. TL;DR

### Recommendation

**Ephemeral computers, phase 1: use Lambda MicroVMs as the default AWS backend.** It is the only AWS product that gives us all of the following with no hosts to run:
- a VM boundary per task
- launch from snapshot (measured roughly 0.4–4.5 s; details in §4.1)
- root and Docker inside (`additionalOsCapabilities: ["ALL"]`)
- a built-in authenticated HTTPS endpoint for previews, plus a shell connector
- suspend/resume
- per-second billing
- both arm64 and x86_64
- a small BYOC footprint (an image, an IAM role, quotas)

It costs about **$0.06–0.09 per 20-min 2 vCPU/4 GB task** (§3). That is roughly 2–3× Fargate or EC2 per task, a premium we pay instead of engineering.

Its hard limits:
- 8 h lifetime, including suspended time
- 32 GB RAM and 32 GB disk at most
- default memory quota of 2 TB per big region, i.e. about 512 concurrent 4 GB sandboxes before a quota increase
- `RunMicrovm` limited to 5 TPS by default
- no fork, and no snapshot taken from a running VM
- egress can only be locked down by routing through a VPC

**Persistent computers, phase 1: one EC2 instance per box.**
- Stop/start, with an EBS gp3 root or home volume.
- Optional hibernation to keep RAM state (RAM < 150 GiB, not on metal, not with nested virt).
- **EBS Volume Clones** (re:Invent 2026: instant, same-AZ, $0.0008/GB) for fork, and EBS snapshots for backup and cross-AZ restore.
- It gives every instance shape, both architectures, Docker, and nested virt on Intel 7th/8th-gen.
- The example box (4 vCPU/8 GB, 50 GB, 132 h/month) costs about **$25/box-month**, and about **$4/month when idle** (EBS only).

**AgentCore Runtime *Instances*** is a credible lower-engineering alternative for persistent boxes:
- EC2 + 12% fee, sessions up to 14 days, EBS volumes that persist across session stops, a `PRIVILEGED` mode with Docker, nested virt, and managed patching, all in the customer's account.
- It costs about **$27.60/box-month** for the same example.
- Evaluate it, but don't bet the product on it: it is new, AgentCore-shaped, has no lifecycle hooks, and its start latency is that of a fresh EC2 instance.

**Do not use Lambda MicroVMs as the persistent box itself.** The 8 h hard cap counts suspended time, and disk is capped at 32 GB. It can be the *fast-resume compute layer* in front of a workspace kept elsewhere (S3/EFS/S3 Files), but every day starts as a new VM.

### Phased path (cheapest to build first, cheapest to run later)

| Phase | Ephemeral | Persistent | Why |
|---|---|---|---|
| **0 — now (weeks)** | Lambda MicroVMs behind our Rust `ComputeProvider` trait. One image per "stack" (base, Node, Python, browser), on both arm64 and x86_64. | EC2 instance per box (launch template + EBS + SSM, no inbound ports); Volume Clones for fork. | Least code. Both are BYOC-friendly through a CloudFormation/Terraform stack. |
| **1 — gaps** | Add an "EC2 lane" for tasks MicroVMs can't run: >32 GB RAM, >32 GB disk, >8 h, GPU, nested virt. Use EC2 Fleet from a small warm pool. | Optionally pilot AgentCore Runtime Instances for customers who want "managed". | Covers every machine shape with the same EC2 code as persistent boxes. |
| **2 — cost at scale** | Our own Firecracker fleet: Graviton `.metal` hosts for arm64, and `m8i`/`c8i` nested-virt (or `.metal`) for x86_64. Spot for ephemeral, with retry on interruption. | Move persistent boxes onto the fleet: memory+disk snapshots to local NVMe/S3, giving pause/resume/fork. Savings Plans / RIs for the base load. | 3–5× lower $/task at ≥ about 150 average concurrent sandboxes (§3.4). This is the E2B/Daytona design; report 01 covers the engineering. |
| Optional middle step | **Nitro Sandboxes** on EKS (Auto Mode) or ECS Managed Instances: a hardware VM per pod/task on ordinary non-metal instances, arm and x86, no extra charge. | — | Fleet prices without running our own VMM. No snapshot, pause or memory overcommit, and Docker-inside is **unverified**. |

**Break-even for phase 2:** fleet cost on on-demand Graviton metal is about $0.019 per task versus about $0.090 on MicroVMs, a saving of about $0.07/task. At a fully loaded engineer cost of about $25k/month **(assumption)**, the fleet pays for one dedicated engineer at about 350k tasks/month (about 160 average concurrent sandboxes). At about 10k tasks/month a fleet's raw infrastructure costs about the same as MicroVMs, because of idle minimum capacity (§3.2). Its infra advantage grows with volume, e.g. about $0.03/task at 50k/month on small hosts **(rough estimate)**, but it only beats MicroVMs all-in once the savings cover the engineering.

---

## 2. Comparison table

*Cold start numbers are measured where a source exists. "Fork" means cloning a running machine including memory.*

| Option | Isolation | Cold start (measured) | Max duration | Max size | Arch | Root / Docker / nested virt | Persistence · snapshot · fork · pause | Inbound preview / egress control | Default scale limits | BYOC | Our eng. effort | (a) $/task |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| **Lambda MicroVMs** | Firecracker VM per MicroVM | Launch→serving p50 3.5 s / p95 4.5 s; first request 0.9 s; resume 0.4–2.6 s | **8 h incl. suspended (hard)** | 16 vCPU / 32 GB RAM / 32 GB disk (peak; baseline ≤4 vCPU/8 GB, bursts 4×) | arm64 + x86_64 | Root in VM ✅; Docker/containerd ✅ with `ALL` caps; nested virt ❌ | Disk+RAM kept across suspend ≤8 h · image snapshots only · ❌ fork · ✅ suspend/resume | Per-VM HTTPS URL (JWE token, HTTP/2, WS, gRPC) ✅ / public egress by default; lockdown only via VPC connector | Memory quota 2,048 GB (big regions), burst 4×; RunMicrovm 5 TPS; adjustable | Good: image + roles + quota | **Low** | $0.058–0.090 |
| Lambda Functions | Firecracker (opaque) | ~100 ms–1 s | 30 min | 10 GB RAM / 10 GB /tmp | both | ❌ / ❌ / ❌ | ❌ | Function URL only / VPC | 1,000 concurrency | Good | — (not a computer) | n/a |
| AgentCore Runtime (microVM) | microVM per session | **(unverified)**, likely seconds | 8 h; idle default 15 min | 8 vCPU / 32 GB (V2), image ≤10 GB | arm64 containers (docs table); x86 rates on pricing page | Root? **(unverified)** / containers inside ❌ (secondary source) / ❌ | 1 GB managed session storage (preview), 14 days · ❌ · ❌ · ❌ | Only via AgentCore invoke/WebSocket proxy / PUBLIC or VPC | 5,000 active sessions (us-east-1), 25 new sessions/s | Medium (AgentCore concepts) | Low–medium | $0.048 (arm) |
| AgentCore Runtime **Instances** | EC2 instance per session (STANDARD mode: user-ns; PRIVILEGED: one agent per instance) | EC2 launch (~15–40 s) **(unverified)** | 14 days per session; volumes persist | Any supported EC2 type, incl. GPU | both | PRIVILEGED = `--privileged` ✅ Docker; nested virt ✅ (capacity-provider flag) | ✅ EBS volumes survive stops · EBS snapshots (DIY) · ❌ · stop/resume | Via AgentCore proxy / VPC | EC2 quotas + AgentCore | Good (runs in customer account) | Low–medium | ≈EC2 +12% |
| Fargate (ECS/EKS) | Firecracker VM per task | 20–60 s typical; ~4 s with heavy image work | Unlimited (Spot: 2-min notice) | 16 vCPU / 120 GB **(unverified)**, 200 GiB ephemeral | both | ❌ privileged; only `SYS_PTRACE` / ❌ Docker / ❌ | EBS volume from snapshot at launch · ❌ RAM · ❌ · ❌ | Needs ALB/NLB or our proxy / SGs, VPC | 100 tasks burst, 20/s sustained | Good | Medium | $0.028 (arm OD), $0.009 (Spot) |
| ECS/EKS on EC2 + Kata/Firecracker | VM per pod (Kata on `.metal` or C8i/M8i/R8i nested) | 1–5 s pod (Kata) **(unverified)** | Unlimited | Host-bound | x86 nested; arm only on metal | ✅ / ✅ / depends | DIY | K8s ingress / NetworkPolicy | EC2 limits | Medium–hard (customer runs a cluster) | High | ≈fleet |
| **Nitro Sandboxes** (EKS Auto Mode, ECS Managed Instances, raw EC2) | Nitro-hypervisor VM per pod/task, alongside parent instance | ~5–6 s cold, ~1 s warm-pool claim (Qovery samples); 400 ms (EKS team, KubeCon) | Unlimited | Fixed at boot; ≥256 MiB; ≤896 per instance | both (most non-metal families) | Root in VM; Docker-inside **(unverified)**; ❌ nested | ❌ snapshot / pause / migration | K8s/ECS networking; per-sandbox 100 Mbps default throttle; `network-isolated` mode | 5 sandboxes per vCPU (EKS) | Medium (needs EKS/ECS-MI) | Medium | $0.025 (OD, packed) |
| EC2 instance per task | Nitro VM | ~12–20 s to user-data (AL2023); start-from-stopped ~4 s faster | Unlimited | Every shape (to 384 vCPU / 3 TB+) | both | ✅ / ✅ / ✅ on Intel 7th/8th gen | EBS · snapshots, **Volume Clones** · ❌ RAM fork · hibernate | Public IP/IPv6 or ALB / SGs, VPC | RunInstances: 1,000 burst, 2/s sustained (dynamic to 20/s) | Very good | Medium | $0.029 (c8g.large) |
| **Own Firecracker fleet** (metal / nested) | Firecracker VM | Snapshot restore 25–180 ms; cold boot ~1–4.5 s | Unlimited | Host-bound | arm (metal) + x86 (metal or nested) | ✅ / ✅ / ✅ (on host) | ✅ RAM+disk snapshots · ✅ CoW fork · ✅ pause | Our proxy / our nftables | Our scheduler | Medium (customer runs our AMI + ASG) | **High** | $0.006–0.022 at scale |
| AWS Batch | EC2/Fargate underneath | Queue + launch: tens of s to minutes **(unverified)** | Unlimited | As EC2/Fargate | both | As backend | ❌ | ❌ inbound | — | Good | Medium | ≈EC2/Fargate |
| CodeBuild | VM per build (EC2) / Lambda | ~tens of s **(unverified)** | 36 h **(unverified)**; Lambda compute shorter | Up to 72 vCPU/145 GB **(unverified)** | both | Privileged mode ✅ Docker (EC2 compute) | ❌ | ❌ inbound | Concurrency quotas | Good | Medium | $0.071 (arm1.small) |
| App Runner | — | — | — | — | — | — | — | — | **Closed to new customers 2026-04-30** | — | — | excluded |
| Lightsail | VM | minutes **(unverified)** | Unlimited | to 64 vCPU / 512 GB bundles | x86 **(unverified)** | ✅ | Snapshots · ❌ · stop (billed anyway) | Static IP | Low default quotas **(unverified)** | Poor (separate console/API) | Low | n/a (monthly) |
| WorkSpaces / Cloud9 / CodeCatalyst | VDI / IDE | minutes | — | — | — | — | — | — | Cloud9 closed (2024), CodeCatalyst closed (2025-11-07) | Poor | — | excluded |

---

## 3. Cost worked examples (us-east-1)

### 3.0 Price inputs used

| Item | Price | Source |
|---|---|---|
| Lambda MicroVMs (arm64) vCPU | $0.0000276944 per vCPU-s ($0.0997/vCPU-h) | [Lambda pricing](https://aws.amazon.com/lambda/pricing/) |
| Lambda MicroVMs (arm64) memory | $0.0000036667 per GB-s ($0.0132/GB-h) | same |
| MicroVM snapshot write (suspend) / read (launch, resume) | $0.0038/GB / $0.00155/GB | same |
| MicroVM image and suspended-state storage | $0.08/GB-month (image: 1-week minimum) | same |
| Lambda MicroVMs **x86_64** rates | **Not found (unverified).** Pricing page has an x86 tab that did not render. Assume roughly +20% vs arm until checked. | — |
| AgentCore Runtime v2 consumption | arm $0.1276/vCPU-h + $0.0169/GB-h; x86 $0.1505 + $0.0199. CPU not billed during I/O wait; memory billed while the session lives. | [AgentCore pricing](https://aws.amazon.com/bedrock/agentcore/pricing/) |
| AgentCore Runtime Instances | EC2 on-demand + 12% management fee (SP/RI discount applies to EC2 part only) | same |
| Fargate on-demand | x86 $0.04048/vCPU-h + $0.004446/GB-h; arm $0.03238 + $0.00356; 1-min minimum | [Fargate pricing](https://aws.amazon.com/fargate/pricing/) |
| Fargate Spot (snapshot) | x86 $0.0130 + $0.001425; arm $0.0104 + $0.001141 | [DoiT tracker](https://www.doit.com/compute/fargate) (third-party) |
| EC2 on-demand (selected) | c8g.large $0.07976; c8g.xlarge $0.15952; c8i.large $0.09371; c8i.xlarge $0.18742; t4g.medium $0.0336; m8g.metal-48xl $8.61696 (192 vCPU/768 GiB); m8i.48xlarge = m8i.metal-48xl $10.16064 (192/768); m8i.4xlarge $0.84672; m9g.48xlarge $9.39264; c8i.48xlarge $8.99616 (192/384) | AWS price feed `b0.p.awsstatic.com/.../ec2-ondemand-without-sec-sel/US East (N. Virginia)/Linux`, published 2026-12-14 |
| EC2 Spot (snapshot, 2026-12-15) | m8g.metal-48xl $2.662 (−69%); m8i.48xlarge $3.118 (−69%); m8g.xlarge $0.093 (−48%) | [Vantage](https://instances.vantage.sh/aws/ec2/m8g.metal-48xl) (third-party) |
| EC2 RI proxy for Savings Plans | m8g 1-yr = 0.662× OD, 3-yr = 0.454× OD (standard RI, no upfront). Same ratios applied to m8i **(estimate)**. | Vantage / ec2.shop |
| EBS | gp3 $0.08/GB-mo; snapshot $0.05/GB-mo (archive $0.0125); Fast Snapshot Restore $0.75 per DSU-hour; **Volume Clones $0.0008/GB** one-time | [EBS pricing](https://aws.amazon.com/ebs/pricing/) |
| EFS / S3 Files | EFS Standard $0.30/GB-mo; S3 Files: S3 storage $0.023/GB-mo + $0.30/GB-mo on the actively cached subset, $0.03/GB cache read, $0.06/GB cache write | [S3 Files guide](https://computingforgeeks.com/amazon-s3-files-pricing-cost-calculator/) (third-party; check official page) |
| CodeBuild | arm1.small $0.0034/min; general1.small $0.005/min (rounded up per minute) | [cicdcalculator](https://cicdcalculator.com/aws-codebuild-pricing) (third-party) |
| Lightsail | Xlarge-16GB (4 vCPU/16 GB/320 GB) $84/mo | [Lightsail bundles](https://docs.aws.amazon.com/lightsail/latest/userguide/amazon-lightsail-bundles.html) |

### 3.1 (a) One ephemeral task: 2 vCPU / 4 GB, 20 min, 30% average CPU

Billed time is 1,200 s. Where a launch overhead is billed (Fargate, EC2), 21 min is used.

| Option | Arithmetic | **$/task** |
|---|---|---|
| Lambda MicroVMs, fixed 4 GB/2 vCPU baseline | 1,200 s × (2 × 0.0000276944 + 4 × 0.0000036667) = 1,200 × 0.0000700556 = $0.08407; + snapshot read of a ~4 GB image, 4 × $0.00155 = $0.0062 | **$0.0903** |
| Lambda MicroVMs, 2 GB/1 vCPU baseline, auto-burst to 4 GB/2 vCPU 30% of the time | 0.7 × 1,200 × 0.0000350278 = $0.02942; + 0.3 × 1,200 × 0.0000700556 = $0.02522; + 2 GB snapshot read $0.0031 | **$0.0577** |
| AgentCore Runtime v2, arm | CPU 2 × 0.30 × (1,200/3,600) h × $0.1276 = $0.02552; memory 4 GB × 0.3333 h × $0.0169 = $0.02253 | **$0.0481** (x86: $0.0566) |
| Fargate arm, on-demand | (2 × 0.03238 + 4 × 0.00356) = $0.07900/h × 0.35 h | **$0.0277** (x86: $0.0346) |
| Fargate arm, Spot | (2 × 0.0104 + 4 × 0.001141) = $0.02536/h × 0.35 h | **$0.0089** (x86: $0.0111) |
| EC2 c8g.large per task (2 vCPU/4 GB), on-demand | $0.07976 × 0.35 h = $0.02792; + 20 GB gp3 × $0.08/730 × 0.35 = $0.00077 | **$0.0287** (c8i.large: $0.0336) |
| EC2 c8g.large Spot (assume −60%) | $0.0319 × 0.35 + $0.00077 | **≈$0.0119** |
| EC2 t4g.medium (burstable; 30% > 20% baseline) | $0.0336 × 0.35 = $0.01176; + EBS $0.00077; + surplus credits 0.10 × 2 vCPU × 0.35 h × $0.04 = $0.0028 | **$0.0153** |
| CodeBuild arm1.small | 21 min × $0.0034 | **$0.0714** |
| Own Firecracker fleet, high utilisation (§3.4) | m8g.metal-48xl on-demand: $0.0561 per sandbox-hour ÷ 3 | **$0.0187** (Spot $0.0061) |

**Hidden cost to budget for:** egress from VPC-based options (Fargate, EC2, fleet) through a **NAT Gateway** costs $0.045/GB processed plus $0.045/h per gateway. A task that pulls 1 GB of npm/pip/Docker layers adds about **$0.045/task**, more than the Fargate compute itself. Mitigations:
- Use public subnets with IPv6 and an egress-only IGW (free), or a public IPv4 ($0.005/h, about $0.0017/task).
- Use an S3 gateway endpoint (free) for ECR layers and caches.
- Run a pull-through cache.

Lambda MicroVMs' default internet egress is outside your VPC, so it avoids NAT. Data transfer *out* still bills at standard rates.

### 3.2 (b) The same task × 10,000 per month

10,000 × 1,200 s = 3,333 sandbox-hours/month, about **4.6 average concurrent sandboxes**.

| Option | Arithmetic | **$/month** | Notes |
|---|---|---|---|
| Lambda MicroVMs, fixed baseline | 10,000 × $0.0903 | **$903** | + image storage (5 images × 4 GB × $0.08 = $1.60) |
| Lambda MicroVMs, burst baseline | 10,000 × $0.0577 | **$577** | AWS's own CI example: 10k jobs × 10 min at 4 vCPU/8 GB, bursting to 16/32 = **$0.112/job** ([pricing page](https://aws.amazon.com/lambda/pricing/)) |
| AgentCore Runtime v2 arm | 10,000 × $0.0481 | **$481** | Doesn't fit our workload (no Docker, proxy-only ingress) |
| Fargate arm OD / Spot | 10,000 × $0.0277 / $0.0089 | **$277 / $89** | No Docker inside, 20–60 s start |
| EC2 per task c8g.large OD / Spot | 10,000 × $0.0287 / $0.0119 | **$287 / $119** | 15–40 s start unless pre-warmed; a warm pool adds idle cost |
| Own fleet, **small scale** | Average concurrency 4.6, peak about 5× = 23. m8i.4xlarge (16 vCPU/64 GB) holds 18 sandboxes, so 1–2 hosts; average 1.3 hosts × 730 h × ($0.84672 + $0.022 EBS) | **≈$824** | **No cheaper than MicroVMs at this volume**, plus large engineering cost |
| Own fleet, if volume were ≥150 average concurrent | 10,000 × $0.0187 (OD) / $0.0061 (Spot) | $187 / $61 | Only reachable at about 300k+ tasks/month; shown for scale |

### 3.3 (c) Persistent box: 4 vCPU / 8 GB, 50 GB disk, used 6 h/day × 22 days = 132 h/month, idle otherwise

| Option | Arithmetic | **$/box-month** | Idle-only cost | Notes |
|---|---|---|---|---|
| **EC2 c8g.xlarge, stop/start** | 132 × $0.15952 = $21.06; + 50 GB gp3 × $0.08 = $4.00 | **$25.06** | $4.00 | arm. Add public IPv4 while running: 132 × $0.005 = $0.66 |
| EC2 c8i.xlarge, stop/start | 132 × $0.18742 = $24.74; + $4.00 | **$28.74** | $4.00 | x86 (nested-virt capable) |
| EC2 + hibernation (keep RAM) | + 8 GB extra root for RAM image × $0.08 = $0.64 | **≈$25.70** | $4.64 | RAM < 150 GiB; not metal; not with nested virt; ≤60 days hibernated |
| EC2 always on (reference) | 730 × $0.15952 + $4.00 | $120.45 | — | What "no stop/start" costs |
| **AgentCore Runtime Instances** (c8g.xlarge) | 132 × $0.15952 × 1.12 = $23.58; + EBS $4.00 | **$27.58** | $4.00 | Assumes `idleInstanceTimeout` stops the instance when idle |
| Fargate arm + EBS-from-snapshot | (4 × 0.03238 + 8 × 0.00356) = $0.158/h × 132 = $20.86; + EBS while running 50 × 0.08 × 132/730 = $0.72; + snapshot 50 GB × $0.05 = $2.50 | **≈$24.08** | $2.50 | No Docker, no root; every start is a 30–60 s cold start plus lazy volume hydration |
| Lambda MicroVMs, fixed 8 GB/4 vCPU | 132 h × $0.5044/h = $66.58; snapshots: 6 suspends/day × 22 × 8 GB × $0.0038 = $4.01 write, 7 resumes/day × 22 × 8 GB × $0.00155 = $1.91 read; + workspace on EFS Standard 50 GB × $0.30 = $15.00 | **≈$87.50** | $15.00 | **Not a real persistent box:** VM dies after 8 h including suspended time, and disk ≤32 GB, so the workspace must live on EFS/S3 Files |
| Lambda MicroVMs, 2 GB/1 vCPU baseline bursting to 8/4 for 25% | 132 × (0.75 × $0.1261 + 0.25 × $0.5044) = $29.13; + snapshots $5.92 (8 GB, conservative); + S3 Files (50 × $0.023 + 5 GB hot × $0.30 = $2.65) | **≈$37.70** | $2.65 | Same caveats. S3 Files mount inside MicroVM is DIY (needs `ALL` caps + VPC connector) unless the reported 2026-11-29 "mount without VPC" feature is confirmed **(unverified)** |
| Lightsail Xlarge-16GB | flat | **$84.00** | $84.00 | Billed while it exists **(unverified that stopped instances bill, believed so)** |
| Own fleet, on-demand host | 4 vCPU/8 GB = 2 slots × $0.0561/h = $0.1122/h × 132 = $14.81; + idle state (50 GB disk + 8 GB RAM image) in S3, 58 × $0.023 = $1.33 | **≈$16.14** | $1.33 | Pause/resume/fork included |
| Own fleet, 3-yr RI/SP host | 2 × $0.0262/h × 132 = $6.92; + $1.33 | **≈$8.25** | $1.33 | Persistent boxes should not sit on Spot |

**Fork costs** (persistent):
- EBS Volume Clone of 50 GB: 50 × $0.0008 = **$0.04**, instant, same AZ.
- Snapshot-based restore in another AZ is free to create, but the volume lazy-loads on first touch unless Fast Snapshot Restore is enabled, at $0.75/h per snapshot per AZ ≈ $548/month. **Don't use FSR per box.**
- Firecracker fleet fork: reflink/dm-thin clone of disk plus MAP_PRIVATE memory restore, about 0.4–2 s, about $0 marginal.

### 3.4 (d) Self-managed Firecracker fleet: density and $/task

Assumptions **(ours, to be validated by load test)**:
- Sandbox = 2 vCPU / 4 GB.
- Host reserves 48 GiB for itself.
- **Memory overcommit 1.25×**, which is realistic with snapshot page sharing (MAP_PRIVATE), balloon and free-page reporting.
- CPU overcommit comes out at about 2.3×, acceptable because average guest CPU is 30%. The result is about 70% real host CPU at full occupancy.
- **Average slot occupancy 70%**, covering bin-packing loss, a warm pool, and burst headroom.
- 2 TB gp3 per host ($160/mo, $0.219/h) for CoW rootfs and snapshot cache.

Formulas:
- Sandboxes per host n = ⌊(RAM − 48) × 1.25 / 4⌋
- $/sandbox-hour = (host $/h + storage $/h) / (n × 0.70)
- $/task = $/sandbox-hour ÷ 3

| Host | Snapshots/fork? | n | CPU OC | On-demand $/sbx-h → **$/task** | Spot | 1-yr SP/RI | 3-yr SP/RI |
|---|---|---|---|---|---|---|---|
| **m8g.metal-48xl** (Graviton4, arm64, 192 vCPU/768 GiB) | ✅ | 225 | 2.34× | $0.0561 → **$0.0187** | $0.0183 → **$0.0061** | $0.0376 → **$0.0125** | $0.0262 → **$0.0087** |
| **m8i.48xlarge** nested virt (Intel Xeon 6, x86_64) | ✅ (L2 guests; I/O overhead) | 225 | 2.34× | $0.0659 → **$0.0220** | $0.0212 → **$0.0071** | $0.0441 → **$0.0147** | $0.0307 → **$0.0102** |
| m8i.metal-48xl (x86_64, no nesting penalty; same price) | ✅ | 225 | 2.34× | $0.0659 → $0.0220 | $0.0212 → $0.0071 | $0.0441 → $0.0147 | $0.0307 → $0.0102 |
| m8g.48xlarge **Nitro Sandboxes** (no memory overcommit; +256 MiB overhead per sandbox) | ❌ | 171 | 1.78× | $0.0738 → **$0.0246** | $0.0241 → $0.0080 | $0.0495 → $0.0165 | $0.0345 → $0.0115 |
| m8i.4xlarge nested (small host for small fleets) | ✅ | 18 | 2.25× | $0.0689 → $0.0230 | $0.0224 → $0.0075 | $0.0462 → $0.0154 | $0.0322 → $0.0107 |

Reading the table:
- Compared with Lambda MicroVMs at $0.058–0.090/task, a well-utilised fleet is **3–5× cheaper on-demand** and **8–15× cheaper on Spot**.
- Spot is acceptable **only for ephemeral tasks with retry.** One metal reclaim kills about 225 sandboxes, and the 2-minute notice is too short to snapshot 225 × 4 GB (about 900 GB) off-host.
- Persistent load belongs on Savings Plans or RIs.
- Utilisation assumptions dominate. At 40% occupancy instead of 70%, costs rise 1.75×.

---

## 4. Per-option notes

### 4.1 Lambda MicroVMs ★ (phase-0 ephemeral)

**Model.**
- You upload a zip containing a Dockerfile and artifacts to S3, built on a Lambda-published Amazon Linux 2023 base image (`base-image-arn`).
- Lambda runs the Dockerfile, starts the app, waits for an optional `/ready` hook, and snapshots disk + memory + processes.
- Every `RunMicrovm` restores that snapshot.
- Lifecycle states: PENDING → RUNNING → SUSPENDING → SUSPENDED → TERMINATING → TERMINATED.
- Lifecycle hooks (`/run`, `/suspend`, `/resume`, `/terminate`) handle per-tenant init. The `runHookPayload` is ≤4 KB, so pass a secret *path*, not the secret.
- Values generated before the snapshot (IDs, RNG seeds, TLS sessions) are **identical in every clone**, so regenerate them in `/run`.

([core concepts](https://docs.aws.amazon.com/lambda/latest/dg/microvms-how-it-works.html), [images](https://docs.aws.amazon.com/lambda/latest/dg/microvms-images.html), [hooks & limits write-up](https://www.matthewswong.com/en/blog/aws-lambda-microvms-ai-agent-sandboxes/))

**Sizes.**
- Baselines: 0.5 GB/0.25 vCPU/8 GB disk, 1/0.5/8, 2/1/8 (default), 4/2/16, 8/4/32.
- Auto vertical scaling up to 4× baseline, so the peak is 16 vCPU / 32 GB RAM. Disk is fixed per baseline, **max 32 GB**.
- Memory is fixed at image build. `RunMicrovm` has no size parameter, so each size needs its own image version ([GitLab runners write-up](https://builder.aws.com/content/3HMopuQnxMhQ2yCDS3U6iFJX1UY/serverless-gitlab-runners-on-aws-lambda-microvms-killing-our-idle-ci-cluster)).

**Isolation & privileges.**
- Firecracker VM with its own kernel.
- `additionalOsCapabilities: ["ALL"]` grants all Linux capabilities *inside the VM*, enough to run dockerd/containerd, mount filesystems and create netns ([images doc](https://docs.aws.amazon.com/lambda/latest/dg/microvms-images.html), [Sealant PR](https://github.com/sealant-sh/sealant/pull/247)).
- Guard the in-guest dockerd socket from nested containers ([jtarchie/steps#353](https://github.com/jtarchie/steps/issues/353)).
- No nested virt and no GPU.

**Cold start / resume (measured, third-party):**
- Launch API returns in 1.17 s; first request from snapshot 911 ms; suspend→resume 1.86 s ([DEV](https://dev.to/aws-builders/aws-lambda-microvms-i-tested-the-new-stateful-serverless-primitive-40jf)).
- RunMicrovm→serving authenticated traffic p50 3.54 s, p95 4.49 s; auto-resume first request 0.7 s ([microvm-ctl](https://github.com/Vivek0712/microvm-ctl)).
- Auto-resume averaged 412 ms ([SimpleAWS](https://newsletter.simpleaws.dev/p/aws-lambda-microvm)).
- Resume grows with size: 1.4 s at ≤2 GB, 2.1 s at 4 GB, 2.9 s at 8 GB. The proxy holds a request about 1.3 s, then returns 502 `MICROVM_CONNECT_FAILED`, so **clients must retry** ([NimmLor benchmark](https://github.com/NimmLor/lambda-coldstarts/pull/9)).

**Duration.**
- `maximumDurationInSeconds` 1–28,800, **including suspended time, not adjustable.**
- Idle auto-suspend (`maxIdleDurationSeconds`) counts *endpoint traffic only*. An agent working via outbound connections looks idle, so set the idle timer high or keep a heartbeat.

**Networking.**
- Inbound: per-MicroVM HTTPS endpoint (HTTP/1.1, HTTP/2, WS, gRPC, SSE), JWE token in `X-aws-proxy-auth` scoped to MicroVM + ports + expiry, port selected by `X-aws-proxy-port`.
- Connectors: `NO_INGRESS`, `SHELL_INGRESS` for an interactive shell.
- **No unauthenticated mode.** Public preview URLs need our own proxy that mints tokens.
- Egress: `INTERNET_EGRESS` by default. To block or filter egress, attach a VPC network connector (subnets + SGs; up to ~10 min to create; fixed for the MicroVM's life) and route through our proxy, NAT or firewall. Omitting the connector does **not** disable egress ([networking reference](https://github.com/aws/agent-toolkit-for-aws/blob/main/skills/specialized-skills/serverless-skills/aws-lambda-microvms/references/networking.md), [Proxylity](https://www.proxylity.com/docs/destinations/lambda-microvm.html)).
- Use IAM `lambda:PassNetworkConnector` to stop roles launching MicroVMs with internet egress.
- Bandwidth: inbound endpoint throughput is capped at 1 MB/s (0.5 GB) up to 16 MB/s (8 GB) per [SimpleAWS](https://newsletter.simpleaws.dev/p/aws-lambda-microvm). **Outbound (package download) bandwidth limits are unknown (unverified). Must test: `npm install` and `docker pull` speed.**

**Quotas** ([official](https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html)):
- Memory across all MicroVMs: **2,048 GB** in us-east-1, us-west-2, us-east-2, ap-northeast-1, eu-west-1, eu-central-1, ap-southeast-2, and 800 GB elsewhere. Burstable 4×, adjustable. **Suspended MicroVMs count.**
- RunMicrovm 5 TPS, ResumeMicrovm 5, SuspendMicrovm 2, CreateMicrovmAuthToken 50 (all adjustable).
- 100 images, 50 versions per image, 5–10 concurrent builds.
- New accounts start lower (relevant for BYOC customers with fresh accounts).
- At 10k concurrent × 4 GB = 40 TB, we need a ~20× quota increase. At 5 TPS, launching 10k takes 33 min, so the rate must be raised too.
- Regions: 5 at launch, 10 on 2026-08-19, 14 by 2026-11-07 ([builder post](https://builder.aws.com/content/3LmNG2STjfdIrh1BIvWkHHDZpsi/lambda-now-comes-in-three-shapes)).

**Persistence / fork.**
- Disk and RAM survive suspend within the 8 h window. That's all.
- No API to snapshot a *running* MicroVM into a new image or clone, so no fork **(confirmed absent as of re:Invent 2026 coverage; recheck)**.
- Durable state must live outside: S3, EFS, or S3 Files. AWS's sample mounts EFS from inside the guest with `ALL` caps + a VPC connector ([sample storage design](https://github.com/aws-samples/sample-multi-tenant-ai-agents-on-lambda-microvm/blob/main/docs/design/storage-options.md)).
- A 2026-11-29 launch reportedly lets MicroVMs and AgentCore mount S3 Files/EFS without VPC setup **(single secondary source, unverified)**.

**BYOC.**
- Customer needs: an S3 bucket for image artifacts, the MicroVM image, an execution role (delivered via IMDSv2 inside the guest), optional network connectors, quota increases, and a cross-account role for our control plane (`lambda:RunMicrovm`, `CreateMicrovmAuthToken`, `GetMicrovm`, `TerminateMicrovm`, `SuspendMicrovm`, `ResumeMicrovm`, `PassNetworkConnector`).
- KMS CMK encryption of images and run-hook payloads arrived 2026-11-20.
- No VPC, cluster or AMI to manage. This is the best BYOC story on the list.

**Rust.** Whether the AWS SDK for Rust's `aws-sdk-lambda` already includes the MicroVM operations is **unverified**. The API is plain SigV4 REST if not.

**Cost.** About 3× Fargate on-demand per resource-hour: 1 vCPU + 2 GB = $0.1261/h vs Fargate arm $0.0395/h. You are paying for snapshot launch, suspend and the managed endpoint ([InfoQ](https://www.infoq.com/news/2026/06/aws-lambda-microvms/)).

### 4.2 Lambda Functions, SnapStart, Managed Instances, Durable functions

- **Functions:** 30-min max since 2026-11-19, 10,240 MB, /tmp ≤10 GB, 1,024 processes, no root, no Docker. Fine for **our control plane** (webhooks, orchestration), not as an agent computer ([quotas](https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html)).
- **SnapStart:** init snapshots for Java/Python/.NET functions. Irrelevant for sandboxes.
- **Managed Instances:** functions on EC2 in your account. EC2 + 15% fee (GPU 9.75%), 3 instances by default (about $201/mo minimum), multi-concurrency per environment. Not per-tenant isolation ([pricing](https://aws.amazon.com/lambda/pricing/), [docs](https://docs.aws.amazon.com/lambda/latest/dg/lambda-managed-instances.html)).
- **Durable functions + MicroVMs** (developer preview, 2026-11-25): checkpointed orchestration that starts MicroVMs, runs steps, and retries. It overlaps with our own Rust orchestrator, so don't take a dependency.

### 4.3 Bedrock AgentCore Runtime / Code Interpreter / Browser

**Runtime microVMs** ([quotas](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/bedrock-agentcore-limits.html), [pricing](https://aws.amazon.com/bedrock/agentcore/pricing/)):
- One microVM per session; 8 h max; idle timeout 15 min (adjustable to 8 h).
- 2 vCPU/8 GB default, up to 8 vCPU/32 GB on platform V2; image ≤10 GB on V2.
- 5,000 active sessions (us-east-1/us-west-2, adjustable); 25 new sessions/s.
- `InvokeAgentRuntimeCommand` runs shell commands (≤1 h).
- Managed session storage (preview): 1 GB per session, kept 14 days.
- Pricing bills **CPU only when not in I/O wait**, which suits LLM-wait-heavy agents. That's why it's cheapest per task among managed options.
- But: no containers inside (per [builder comparison](https://builder.aws.com/content/3GWrLIiQKBHb77gcsu6B8ACWKLW/where-should-claude-code-actually-run-lambda-microvms-vs-agentcore-runtime-vs-a-box-of-your-own), unverified in docs), ingress only through the AgentCore invoke/WebSocket proxy (no arbitrary preview ports), and a 1 GB persistent store.
- **Verdict:** wrong shape for coding-agent computers. It's designed to host the *agent*, not its *computer*.

**Runtime Instances** ([how it works](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-instances-how-it-works.html), [privilege mode](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-instances-privilege-mode.html)):
- EC2 "managed instances" in the customer's account; arm64 + x86_64, GPUs.
- Session = an EC2 instance; ≤14 days, then it stops. Configured EBS volumes **persist across stops** and are re-attached on the next invoke with the same session ID.
- `PRIVILEGED` = `docker run --privileged`, one agent per instance. `STANDARD` = user-ns + seccomp, up to 20 agents sharing an instance.
- Nested virtualization can be turned on in the capacity provider.
- Pricing: EC2 + 12% (SP/RI applies to the EC2 part).
- Weaknesses: no lifecycle hooks; first invoke pays EC2 provisioning; changing a capacity provider means duplicating it; launch date and GA status not pinned down **(unverified)**.
- **Verdict:** worth a spike for persistent boxes in BYOC: much of "EC2 per box" with less ops.

**Code Interpreter / Browser:** 2 vCPU/8 GB and 1 vCPU/4 GB, 10 GB disk, 8 h async commands, 1,000 concurrent sessions, $0.0895/vCPU-h + $0.00945/GB-h. Good for "run this snippet" tools, not for full dev computers.

### 4.4 Fargate (ECS/EKS) incl. Fargate Spot

- Firecracker-based VM per task. Up to 16 vCPU / 120 GB **(unverified)**, 20 GiB ephemeral storage free and up to 200 GiB. arm64 + x86.
- **Only `SYS_PTRACE` can be added. No privileged mode, so no Docker builds** without rootless BuildKit/Kaniko tricks.
- Cold start typically 20–60 s; p50 24 s / p99 38 s on Graviton in one 2026 benchmark; SOCI lazy loading cuts 15–60% ([SOCI DEV test](https://dev.to/aws-builders/defeating-the-fargate-cold-start-chaos-with-soci-43l9), [arXiv SOCI](https://arxiv.org/pdf/2607.06868)).
- Launch rate: 100 burst / 20 per s sustained; RunTask 20 calls/s × 10 tasks ([throttling](https://docs.aws.amazon.com/AmazonECS/latest/developerguide/throttling.html)).
- Persistence: an EBS volume can be attached at task launch (optionally from a snapshot), so stop = snapshot. No RAM state, no fork, no pause.
- Spot: −50% to −70%, 2-min notice. Whether Fargate Spot supports ARM64 today is **unverified**; DoiT lists ARM Spot prices.
- **Verdict:** cheap, but no Docker-inside and slow cold starts. Not a primary backend for coding agents. Usable as a "lightweight no-Docker task" lane.

### 4.5 ECS/EKS on EC2 with Firecracker/Kata, and AWS Nitro Sandboxes

**Kata on EKS:**
- Needs `/dev/kvm`, so either `.metal` or the Intel nested-virt families.
- Working examples: Kata + Firecracker on c8i spot nodes ([westrik/eks-kata-firecracker](https://github.com/westrik/eks-kata-firecracker)), and Kata + QEMU on c8i.2xlarge ([aws-samples openclaw](https://github.com/aws-samples/sample-multi-tenancy-openclaw-on-eks/blob/main/docs/kata-containers.md)).
- Kata has no user-facing checkpoint (see report 01). Adds the EKS control plane ($0.10/h) and, with Auto Mode, about 12% on EC2.

**AWS Nitro Sandboxes (2026-11-09)** ([builder deep-dive](https://builder.aws.com/content/3M0vABpDk0Quw5cSWrTEXH2qnG9/aws-nitro-sandboxes-what-it-is-how-to-work-with-it-and-how-to-set-it-up), [announcement mirror](https://aws-news.com/article/2026-11-09-introducing-aws-nitro-sandboxes-on-amazon-eks-ecs-and-ec2-for-hardware-isolated-pods-tasks-and-vms)):
- The Nitro hypervisor runs each pod, task or VM as a **first-level guest next to the parent instance**, using Nitro Enclaves plumbing. No nested virt, on ordinary non-metal instances (arm and x86), **no extra charge**.
- Firecracker ≥1.18 is the only supported VMM on raw EC2.
- Up to 896 sandboxes per instance, 5 per vCPU on EKS. Fixed 256 MiB (isolated) or 512 MiB (confidential) overhead per sandbox. CPU and memory fixed at boot.
- Default 100 Mbps network throttle per sandbox (configurable).
- **No snapshot, restore, pause or live migration.** EBS is single-pod.
- EKS needs ≥1.36 (Auto Mode one-liner). ECS works only on ECS Managed Instances. Startup about 5–6 s cold / about 1 s warm claim (Qovery samples); EKS team targets 200 ms.
- Instances with nested virt enabled can't host sandboxes. `.metal` and smallest sizes are excluded.
- **Verdict:** the cheapest *managed-isolation* way to pack many ephemeral sandboxes onto ordinary instances. Viable phase-1.5 for ephemeral. Not useful for persistent pause/fork. Verify Docker-in-sandbox and egress throughput.

**ECS Managed Instances:** EC2 + about 12% fee (per instance), privileged containers supported, Spot and SP supported ([ECS FAQ](https://aws.amazon.com/ecs/faqs/), [pricing calculator sample](https://github.com/aws-samples/sample-ecs-managed-instances-pricing-calculator)).

### 4.6 EC2 direct (on-demand, Spot, warm pools, hibernation, fast-launch)

**Launch time:**
- AL2023 reaches user-data in about 14 s after `RunInstances`.
- Start-from-stopped saves only about 4 s for AL2023 ([Marty Sweet](https://www.martysweet.co.uk/ec2-launch-times/)).
- About 7–8 s of AWS-side time before the first guest instruction ([ec2-boot-bench](https://www.daemonology.net/blog/2021-08-12-EC2-boot-time-benchmarking.html)).
- These numbers are 2021–2023 measurements; no 2026 benchmark was found.

**Fast-launch tricks:**
- Minimal AL2023/Bottlerocket AMI with services trimmed.
- EC2 Auto Scaling **warm pools** (Stopped or Hibernated state: pay only EBS while parked).
- Pre-pulled images baked into the AMI.
- EBS volume initialization rate / FSR only for golden snapshots.
- Volume Clones for per-task copies.

**API limits:** RunInstances request bucket 5 / refill 2/s; resource bucket **1,000 instances burst, 2/s sustained**, dynamically up to 20/s for M/C/R families when the AZ has spare capacity. TerminateInstances refills at 20/s ([EC2 throttling](https://docs.aws.amazon.com/ec2/latest/devguide/ec2-api-throttling.html)). **EC2-per-task does not scale to bursty 1k+ launches without warm pools or quota raises.** Persistent boxes are fine.

**Hibernation:**
- Linux RAM < 150 GiB, encrypted EBS root sized for RAM, ≤60 days, not on metal, not with nested virt.
- Spot hibernates only on interruption.
- Graviton supported **(family list partly unverified)** ([prereqs](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/hibernating-prerequisites.html)).
- Resume time not published **(unverified)**.

**Shapes and arch:** every family: Graviton2–5 (m9g/c9g/r9g GA June 2026), Intel 8th gen, AMD 5th gen, GPUs, metal. This is the "as many machine shapes as possible" answer.

**Persistent fork:** EBS snapshot (incremental, $0.05/GB-mo), **Volume Clones** (instant, same AZ, $0.0008/GB, re:Invent 2026), time-based snapshot copy, EBS multi-AZ volumes (2× price, GA 2026-11-30).

**BYOC:** familiar to every customer. IAM for `ec2:RunInstances` (scoped by tag, launch template, subnet), `iam:PassRole` for the instance profile, SSM for access (no inbound ports). Quotas: on-demand vCPU per family class.

### 4.7 EC2 metal / nested virt + our own Firecracker or Cloud Hypervisor fleet

**Nested virtualization** on virtual instances arrived 2026-02-12/16:
- Families: **C8i, M8i, R8i** (incl. flex), in all commercial regions, KVM or Hyper-V as L1.
- A later AWS re:Post article lists C7i/M7i/R7i (+d, flex), X8i and I7i too **(unverified against the EC2 user guide)**.
- **No Graviton, no AMD.** Not compatible with hibernation or with Nitro Sandboxes.
- AWS still recommends metal for latency-sensitive work.
- Sources: [InfoQ](https://www.infoq.com/news/2026/03/aws-ec2-nested-virtualization/), [The Register](https://www.theregister.com/software/2026/02/17/aws-adds-nested-virtualization-option-for-handful-for-ec2/4656942), [re:Post](https://repost.aws/articles/ARowyP4itvSfSZEmflfvtbUA/nested-virtualization-on-virtual-amazon-ec2-instances).
- Measured: Firecracker snapshot restore on c8i.xlarge (nested) 93 ms wall / 4.1 ms load ([DEV](https://dev.to/oukhay/firecracker-microvms-run-untrusted-code-like-lambda-does-then-snapshot-it-2a6j)); cold boot to SSH 2.3–4.6 s on c8i.large ([microheart](https://github.com/Aj7Ay/microheart)).
- Nested I/O overhead elsewhere: network 4–5× and virtio-blk 4–7× worse ([bex.co analysis](https://bex.co/blog/2026/09/24/e2b-l2-guests-firecracker-nested-virtualization-vs-hetzner-microvms), mostly Azure/GCP data). CPU overhead is small.
- **Must benchmark on m8i/c8i** before committing x86 capacity to nested. Otherwise use `m8i.metal-48xl`, which costs the same as `m8i.48xlarge`.

**Metal options:**
- arm64: m8g/c8g/r8g `.metal-24xl/48xl`, m9g/c9g `.metal-48xl`.
- x86: m8i/c8i/r8i `.metal-48xl/96xl`, m8a/c8a `.metal`.
- Metal instances take longer to boot **(commonly reported several minutes, unverified)**, so fleet scaling needs headroom.

**What we get:** snapshot restore 25–180 ms per sandbox ([NumaVM](https://numavm.com/blog/2026-03-10-1-second-boot/), [PandaStack](https://www.pandastack.ai/blog/snapshot-restore-boot-path/)), CoW fork of running VMs (CodeSandbox: under 2 s for a running VM, [blog](https://codesandbox.io/blog/how-we-clone-a-running-vm-in-2-seconds)), pause-to-disk, memory overcommit via shared snapshot pages, any guest kernel (Docker, even nested KVM with Cloud Hypervisor).

**What we pay:**
- Engineering: report 01 estimates about 6–10 engineer-weeks for an ephemeral MVP plus 6–8 for persistent, fork and egress.
- Ops: host patching, capacity, Spot handling, a snapshot store, per-host networking (TAP + nftables + egress proxy).
- BYOC: the customer runs our AMI in an ASG with an instance profile. Heavier than MicroVMs but standard.

### 4.8 AWS Batch

No extra charge; it schedules jobs onto ECS/EC2/Fargate/EKS. It adds queueing latency **(typically tens of seconds to minutes, unverified)**, has no inbound ports and no persistent concept. **Use only for offline eval sweeps** (e.g. running 10k benchmark tasks overnight on Spot), not for interactive agents.

### 4.9 CodeBuild

- Per-minute EC2 builds (arm1.small $0.0034/min; general1.small $0.005/min), privileged mode for Docker.
- Lambda compute types: per-second, but no Docker.
- Reserved-capacity fleets: always-on, 60-min minimum per instance.
- No inbound ports, no interactive shell beyond session-manager debugging, no persistence.
- Max build timeout is reportedly 36 h **(unverified)**.
- **Verdict:** a CI tool, not an agent computer. Possibly useful as a "run the customer's CI in their account" step.

### 4.10 App Runner, Lightsail, WorkSpaces, Cloud9, CodeCatalyst

- **App Runner:** closed to new customers since 2026-04-30; maintenance mode; ECS Express Mode is the successor (web services, not sandboxes) ([Encore](https://encore.dev/articles/end-of-app-runner)). Excluded.
- **Lightsail:** flat monthly VPS (4 vCPU/16 GB/320 GB = $84/mo). Separate API, low quotas, billed whether in use or not. **Not suitable** for idle-cheap persistent boxes or BYOC automation.
- **WorkSpaces:** VDI for humans, priced per user. Not an API-first agent computer.
- **Cloud9** (closed 2024-07-25) and **CodeCatalyst Dev Environments** (closed 2025-11-07): no AWS-managed "dev box" service remains for new customers ([CodeCatalyst migration](https://docs.aws.amazon.com/codecatalyst/latest/userguide/migration.html)).

### 4.11 Storage for persistent home directories

| Store | Price | Fit |
|---|---|---|
| **EBS gp3** (per box) | $0.08/GB-mo; snapshots $0.05/GB-mo; Volume Clones $0.0008/GB; gp3a adaptive volumes bill stored data | **Best for dev boxes.** Local-disk semantics; `npm install`/`docker` speed; AZ-bound |
| **EFS** | $0.30/GB-mo Standard, much less on IA/Archive tiers; per-GB access charges on elastic throughput | Shared or portable across AZs, attachable to MicroVMs/Fargate. NFS small-file latency hurts `node_modules`/git; use for `$HOME` dotfiles, not build trees |
| **S3 Files** (GA 2026-04-07) | S3 $0.023/GB-mo + $0.30/GB-mo only on the hot cached subset; $0.03/$0.06 per GB cache read/write | **Cheap cold workspace store** with NFS access; good for "workspace survives 8 h MicroVM death". Lambda Functions mount it natively (2026-04-21); MicroVM mounting is DIY unless the 2026-11-29 feature is confirmed **(unverified)** |
| **S3 (tarball / content-addressed chunks)** | $0.023/GB-mo | Our own snapshot store for Firecracker memory/disk images (phase 2) |
| **FSx for OpenZFS** | **(unverified)** prices | Has instant ZFS clones, which could fork shared home dirs; adds a managed filesystem per customer. Revisit only if EBS clones are insufficient |

---

## 5. Risks and open questions for the product owner

1. **Confirm the product.** Was it Lambda **MicroVMs** (`run-microvm`), or AgentCore Code Interpreter/Runtime? The recommendation changes if it was AgentCore.
2. **The 8-hour wall.** MicroVMs (and AgentCore microVMs) die after 8 h *including suspended time*. Are tasks ever longer? Are "persistent" users OK with the VM being recreated daily, with the workspace restored from S3/EFS? If not, persistent boxes must be EC2 or our own fleet.
3. **Disk and RAM ceilings.** MicroVMs: 32 GB disk, 32 GB peak RAM, and memory fixed per image version. Do any customers need bigger repos, monorepo builds, or >32 GB Docker caches? Those go to the EC2 lane.
4. **Egress policy.** Do we need per-task allow-listing (package registries only, no exfil)? MicroVMs can only be locked down by routing through a VPC connector, which brings back NAT/firewall cost and complexity and needs a Bedrock/LLM VPC endpoint if the agent calls the model from inside.
5. **Bandwidth.** MicroVM endpoint throughput is capped (1–16 MB/s by size). Outbound throughput for package installs and image pulls is undocumented. **Must benchmark** `npm ci`, `pip install` and `docker pull` of a 1 GB image.
6. **Quotas and launch rate at 1k–10k concurrency.** MicroVMs: 2 TB memory default (about 512 × 4 GB), RunMicrovm 5 TPS. AgentCore: 5,000 sessions, 25/s. EC2: 2 launches/s sustained. Fargate: 20/s. Every BYOC customer starts at defaults (new accounts lower), so onboarding needs a quota-request runbook, and we should design a launch queue with backoff.
7. **Region coverage.** MicroVMs run in 14 regions. Which customer regions must we support (EU sovereignty, GovCloud)? EC2 is everywhere.
8. **x86 MicroVM pricing and parity.** x86_64 arrived in Nov 2026, but rates weren't confirmed in this research. Check before quoting customers.
9. **Fork/snapshot as a product feature.** If "fork this agent's computer mid-run" is core UX, only our own Firecracker fleet provides it (EBS Volume Clones give disk-only fork for EC2 boxes). That decides how early phase 2 starts.
10. **Phase-2 trigger.** Agree on a volume (e.g. >150 average concurrent sandboxes or >$15k/month MicroVM spend) at which we fund the fleet. Below that, MicroVMs is cheaper all-in.
11. **Spot exposure.** Spot only for ephemeral with idempotent retry; never for persistent boxes on metal hosts (225 VMs per reclaim).
12. **Nested-virt performance.** x86 fleet on m8i/c8i nested vs `.metal` costs the same per vCPU; nested only wins on smaller host sizes and faster scaling. Benchmark I/O before choosing.
13. **Vendor lock-in.** Lambda MicroVMs' image format (Dockerfile + snapshot), hooks and JWE ingress are proprietary. Keep our in-guest agent (exec/files/ports over HTTP) identical across MicroVMs, EC2 and the Firecracker fleet so backends are swappable.
14. **Unverified items to close:** AgentCore Runtime Instances GA date/regions; Docker inside Nitro Sandboxes; the S3 Files/EFS mount-without-VPC feature for MicroVMs (2026-11-29); Fargate max size and ARM Spot; CodeBuild max timeout; FSx OpenZFS pricing; EC2 nested-virt family list beyond C8i/M8i/R8i; hibernation resume latency; whether the Rust AWS SDK exposes MicroVM APIs.

---

### Source index (primary first)

- AWS: [Lambda MicroVMs what's new](https://aws.amazon.com/about-aws/whats-new/2026/06/aws-lambda-microvms/) · [News Blog](https://aws.amazon.com/blogs/aws/run-isolated-sandboxes-with-full-lifecycle-control-aws-lambda-introduces-microvms/) · [Compute Blog](https://aws.amazon.com/blogs/compute/announcing-lambda-microvms-serverless-compute-environments-with-vm-level-isolation-and-near-instant-startup/) · [MicroVM concepts](https://docs.aws.amazon.com/lambda/latest/dg/microvms-how-it-works.html) · [MicroVM images](https://docs.aws.amazon.com/lambda/latest/dg/microvms-images.html) · [Lambda quotas](https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html) · [Lambda pricing](https://aws.amazon.com/lambda/pricing/) · [AgentCore pricing](https://aws.amazon.com/bedrock/agentcore/pricing/) · [AgentCore quotas](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/bedrock-agentcore-limits.html) · [AgentCore Instances](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-instances-how-it-works.html) · [AgentCore privilege mode](https://docs.aws.amazon.com/bedrock-agentcore/latest/devguide/runtime-instances-privilege-mode.html) · [Fargate pricing](https://aws.amazon.com/fargate/pricing/) · [Fargate throttling](https://docs.aws.amazon.com/AmazonECS/latest/developerguide/throttling.html) · [EC2 API throttling](https://docs.aws.amazon.com/ec2/latest/devguide/ec2-api-throttling.html) · [EC2 hibernation prereqs](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/hibernating-prerequisites.html) · [EBS pricing](https://aws.amazon.com/ebs/pricing/) · [ECS FAQ](https://aws.amazon.com/ecs/faqs/) · [Lightsail bundles](https://docs.aws.amazon.com/lightsail/latest/userguide/amazon-lightsail-bundles.html) · [CodeCatalyst migration](https://docs.aws.amazon.com/codecatalyst/latest/userguide/migration.html) · [aws-samples MicroVM agents](https://github.com/aws-samples/sample-multi-tenant-ai-agents-on-lambda-microvm) · [AWS agent-toolkit MicroVM networking](https://github.com/aws/agent-toolkit-for-aws/blob/main/skills/specialized-skills/serverless-skills/aws-lambda-microvms/references/networking.md) · EC2 price feed (b0.p.awsstatic.com, 2026-12-14).
- Press/analysis: [InfoQ MicroVMs](https://www.infoq.com/news/2026/06/aws-lambda-microvms/) · [The Register MicroVMs](https://www.theregister.com/devops/2026/06/23/aws-debuts-lambda-microvms-with-up-to-8-hours-runtime/5260035) · [InfoQ nested virt](https://www.infoq.com/news/2026/03/aws-ec2-nested-virtualization/) · [re:Invent 2026 roundup](https://www.logeshwaran.org/2026/12/aws-reinvent-2026-announcements.html) · [Nitro Sandboxes deep-dive](https://builder.aws.com/content/3M0vABpDk0Quw5cSWrTEXH2qnG9/aws-nitro-sandboxes-what-it-is-how-to-work-with-it-and-how-to-set-it-up) · [Where should Claude Code run](https://builder.aws.com/content/3GWrLIiQKBHb77gcsu6B8ACWKLW/where-should-claude-code-actually-run-lambda-microvms-vs-agentcore-runtime-vs-a-box-of-your-own).
- Measurements: [SimpleAWS](https://newsletter.simpleaws.dev/p/aws-lambda-microvm) · [microvm-ctl](https://github.com/Vivek0712/microvm-ctl) · [DEV MicroVM test](https://dev.to/aws-builders/aws-lambda-microvms-i-tested-the-new-stateful-serverless-primitive-40jf) · [NimmLor cold starts](https://github.com/NimmLor/lambda-coldstarts/pull/9) · [Marty Sweet EC2 launch](https://www.martysweet.co.uk/ec2-launch-times/) · [NumaVM Firecracker](https://numavm.com/blog/2026-03-10-1-second-boot/) · [PandaStack restore path](https://www.pandastack.ai/blog/snapshot-restore-boot-path/) · [CodeSandbox clone](https://codesandbox.io/blog/how-we-clone-a-running-vm-in-2-seconds) · [microheart on c8i](https://github.com/Aj7Ay/microheart).
