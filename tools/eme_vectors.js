// Generate EME + filename vectors with Drime's own web EME code (cut from main.js).
const fs=require('fs'),crypto=require('crypto');
function xt(_t,_a,_P,gen){return new Promise((res,rej)=>{const g=gen();function step(v){let r;try{r=g.next(v)}catch(e){return rej(e)}if(r.done)return res(r.value);Promise.resolve(r.value).then(step,rej)}step()})}
const body=fs.readFileSync(process.argv[2]||__dirname+'/eme_web_body.js','utf8');
const wt=new Function('xt',body+';return wt;')(xt);
class BC{constructor(k){this.k=k}blockSize(){return 16}
 encrypt(dst,src){const c=crypto.createCipheriv('aes-256-ecb',this.k,null);c.setAutoPadding(false);dst.set(c.update(src))}
 decrypt(dst,src){const c=crypto.createDecipheriv('aes-256-ecb',this.k,null);c.setAutoPadding(false);dst.set(c.update(src))}}
const b32=s=>{const A='ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';let bits=0,v=0,o='';for(const x of s){v=(v<<8)|x;bits+=8;while(bits>=5){o+=A[(v>>>(bits-5))&31];bits-=5}}if(bits>0)o+=A[(v<<(5-bits))&31];return o.toLowerCase()};
(async()=>{
 const key=Buffer.alloc(32,0x11),tw=Buffer.alloc(16,0x22),bc=new BC(key);
 const p48=new Uint8Array(48).map((_,i)=>i);
 const c48=await wt(bc,tw,p48,true);
 console.log('EME48',Buffer.from(c48).toString('hex'));
 for(const n of ['a','hello world.txt','exactly16bytes!!']){const e=new TextEncoder().encode(n),pad=16-e.length%16,buf=new Uint8Array(e.length+pad);buf.set(e);
  console.log('NAME',JSON.stringify(n),b32(await wt(new BC(Buffer.alloc(32,0x33)),Buffer.alloc(16,0x44),buf,true)));}
})();
