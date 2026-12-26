//! iOS 上没有 `/etc/resolv.conf`，iroh 自带的解析器读不到系统 DNS，会直接改用国外的公共 DNS，
//! 国内网络下常常连不上信令。这里向 libresolv 要当前网络的 DNS；它们都失败时 iroh 仍会退到公共 DNS。

use std::{
    ffi::{c_int, c_void},
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    pin::Pin,
    sync::OnceLock,
    time::Duration,
};

use iroh::dns::{BoxIter, DnsError, DnsResolver, NameserverConfig, Resolver, TxtRecordData};

type Lookup<T> = Pin<Box<dyn Future<Output = Result<BoxIter<T>, DnsError>> + Send + 'static>>;

/// 外层的 [`DnsResolver`] 自己管超时，这里只防止查询一直不结束。
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
/// `resolv.h` 里的 `MAXNS`。
const MAX_SERVERS: usize = 3;

pub fn resolver() -> DnsResolver {
    DnsResolver::custom(SystemDns::default())
}

/// 第一次查询时才读系统 DNS；换网络后 iroh 调用 `reset`，换一个新的再读一次。
#[derive(Debug, Default)]
struct SystemDns(OnceLock<DnsResolver>);

impl SystemDns {
    fn inner(&self) -> DnsResolver {
        self.0
            .get_or_init(|| {
                let servers = system_servers();
                diag::log!("ios dns: {} system nameservers", servers.len());
                DnsResolver::builder()
                    .add_nameserver_configs(servers.into_iter().map(NameserverConfig::udp))
                    .build()
            })
            .clone()
    }
}

impl Resolver for SystemDns {
    fn lookup_ipv4(&self, host: String) -> Lookup<Ipv4Addr> {
        let dns = self.inner();
        Box::pin(async move {
            let found: Vec<_> = dns.lookup_ipv4(host, LOOKUP_TIMEOUT).await?
                .filter_map(|ip| match ip { IpAddr::V4(ip) => Some(ip), IpAddr::V6(_) => None })
                .collect();
            Ok(Box::new(found.into_iter()) as BoxIter<_>)
        })
    }

    fn lookup_ipv6(&self, host: String) -> Lookup<Ipv6Addr> {
        let dns = self.inner();
        Box::pin(async move {
            let found: Vec<_> = dns.lookup_ipv6(host, LOOKUP_TIMEOUT).await?
                .filter_map(|ip| match ip { IpAddr::V6(ip) => Some(ip), IpAddr::V4(_) => None })
                .collect();
            Ok(Box::new(found.into_iter()) as BoxIter<_>)
        })
    }

    fn lookup_txt(&self, host: String) -> Lookup<TxtRecordData> {
        let dns = self.inner();
        Box::pin(async move {
            let found: Vec<_> = dns.lookup_txt(host, LOOKUP_TIMEOUT).await?.collect();
            Ok(Box::new(found.into_iter()) as BoxIter<_>)
        })
    }

    fn clear_cache(&self) {
        if let Some(dns) = self.0.get() {
            dns.clear_cache();
        }
    }

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(Self::default())
    }
}

/// `union res_sockaddr_union`：前面是 `sockaddr_in` / `sockaddr_in6`，总共 128 字节。
#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct ServerAddr([u8; 128]);

/// `struct __res_state`。真实大小 552 字节，多留一些；内容只由 libresolv 读写。
#[repr(C, align(16))]
struct State([u8; 2048]);

#[link(name = "resolv")]
unsafe extern "C" {
    fn res_9_ninit(state: *mut c_void) -> c_int;
    fn res_9_getservers(state: *mut c_void, servers: *mut ServerAddr, count: c_int) -> c_int;
    fn res_9_ndestroy(state: *mut c_void);
}

fn system_servers() -> Vec<IpAddr> {
    let mut state = Box::new(State([0; 2048]));
    let raw = (&raw mut *state).cast::<c_void>();
    let mut servers = [ServerAddr([0; 128]); MAX_SERVERS];
    // SAFETY: state 清零、对齐且比真实结构大，生命周期覆盖这几次调用；servers 的元素大小与
    // `res_sockaddr_union` 一致，个数如实传入。初始化成功后才读取和销毁。
    let count = unsafe {
        if res_9_ninit(raw) != 0 {
            return Vec::new();
        }
        let count = res_9_getservers(raw, servers.as_mut_ptr(), MAX_SERVERS as c_int);
        res_9_ndestroy(raw);
        count
    };
    servers.iter().take(count.clamp(0, MAX_SERVERS as c_int) as usize).filter_map(|s| parse(&s.0)).collect()
}

/// BSD 的 `sockaddr`：长度 1 字节、协议族 1 字节、端口 2 字节，IPv4 地址从 4 开始，IPv6 从 8 开始。
fn parse(raw: &[u8; 128]) -> Option<IpAddr> {
    const AF_INET: u8 = 2;
    const AF_INET6: u8 = 30;
    let ip = match raw[1] {
        AF_INET => IpAddr::from(<[u8; 4]>::try_from(&raw[4..8]).ok()?),
        AF_INET6 => IpAddr::from(<[u8; 16]>::try_from(&raw[8..24]).ok()?),
        _ => return None,
    };
    // 链路本地的 IPv6 要带网卡编号才能用，这里传不过去
    let usable = !ip.is_unspecified() && !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local());
    usable.then_some(ip)
}
