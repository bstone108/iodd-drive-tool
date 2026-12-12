pub fn sample_iso(label: &str) -> Vec<u8> {
    let mut image = vec![0u8; 18 * 2048];
    let pvd = &mut image[16 * 2048..17 * 2048];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1;
    let mut id = [b' '; 32];
    let bytes = label.as_bytes();
    id[..bytes.len().min(32)].copy_from_slice(&bytes[..bytes.len().min(32)]);
    pvd[40..72].copy_from_slice(&id);
    let end = &mut image[17 * 2048..18 * 2048];
    end[0] = 255;
    end[1..6].copy_from_slice(b"CD001");
    end[6] = 1;
    image
}

pub fn sample_udf() -> Vec<u8> {
    let mut image = vec![0u8; 20 * 2048];
    write_id(&mut image[16 * 2048..], 0, b"BEA01");
    write_id(&mut image[17 * 2048..], 0, b"NSR02");
    write_id(&mut image[18 * 2048..], 0, b"TEA01");
    image
}

pub fn hybrid_iso() -> Vec<u8> {
    let mut image = sample_iso("HYBRID");
    image[510] = 0x55;
    image[511] = 0xAA;
    image[446] = 0x80;
    image[450] = 0x07;
    image
}

fn write_id(sector: &mut [u8], kind: u8, id: &[u8; 5]) {
    sector[0] = kind;
    sector[1..6].copy_from_slice(id);
    sector[6] = 1;
}
