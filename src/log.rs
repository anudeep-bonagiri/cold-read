//! The kernel's log, from its ring in memory: what `dmesg` would say, had the machine still been able to run it.

use anyhow::{Context, Result, ensure};

use crate::kernel::{Kernel, clean};

impl Kernel {
    pub fn log(&self) -> Result<Vec<(u64, String)>> {
        let info = |kind: &str, name: &str| -> Result<u64> {
            let key = format!("{kind}({name})=");
            self.info.lines().find_map(|l| l.strip_prefix(&key)).and_then(|v| v.parse().ok()).with_context(|| format!("the kernel does not say {name}"))
        };
        let offset = |name: &str| info("OFFSET", name);
        let ring = self.u64(self.symbol("prb")?)?;
        let descriptors = ring + offset("printk_ringbuffer.desc_ring")?;
        let text = ring + offset("printk_ringbuffer.text_data_ring")?;
        let count = 1u64 << self.u32(descriptors + offset("prb_desc_ring.count_bits")?)?;
        let room = 1u64 << self.u32(text + offset("prb_data_ring.size_bits")?)?;
        ensure!(count <= 1 << 22 && room <= 1 << 28, "the log's sizes cannot be right");
        let (descs, infos) = (self.u64(descriptors + offset("prb_desc_ring.descs")?)?, self.u64(descriptors + offset("prb_desc_ring.infos")?)?);
        let data = self.u64(text + offset("prb_data_ring.data")?)?;
        let (desc_size, info_size) = (info("SIZE", "prb_desc")?, info("SIZE", "printk_info")?);
        let blocks = offset("prb_desc.text_blk_lpos")?;
        let (tail, head) = (self.u64(descriptors + offset("prb_desc_ring.tail_id")?)?, self.u64(descriptors + offset("prb_desc_ring.head_id")?)?);
        let (mut out, mut id, mut spent) = (Vec::new(), tail, 0);
        // the ring has room for `count` lines and `room` bytes of them, whatever its head and tail say
        for _ in 0..count {
            let slot = id % count;
            let desc = descs + slot * desc_size;
            // the top two bits say how far its writer got: 1 is committed, 2 is final (kernel/printk/printk_ringbuffer.h)
            let state = self.u64(desc + offset("prb_desc.state_var")?)? >> 62;
            let begin = self.u64(desc + blocks + offset("prb_data_blk_lpos.begin")?)?;
            let next = self.u64(desc + blocks + offset("prb_data_blk_lpos.next")?)?;
            if (state == 1 || state == 2) && begin & 1 == 0 {
                let about = infos + slot * info_size;
                let mut length = [0; 2];
                self.read(about + offset("printk_info.text_len")?, &mut length)?;
                // a block that would go over the end of the ring is put at its start
                let at = if begin / room == next / room || next % room == 0 { begin % room } else { 0 };
                let mut line = vec![0; usize::from(u16::from_le_bytes(length))];
                spent += line.len() as u64;
                ensure!(spent <= room, "the log says more than it has room for");
                self.read(data + at + 8, &mut line)?;
                out.push((self.u64(about + offset("printk_info.ts_nsec")?)?, String::from_utf8_lossy(&line).lines().map(clean).collect::<Vec<_>>().join("\n")));
            }
            if id == head {
                break;
            }
            id = (id + 1) & (u64::MAX >> 2);
        }
        Ok(out)
    }
}
