// Isolated UI preview. Never loads api.js or contacts the desktop control server.
const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');
const root = path.resolve(__dirname, '../src');
const mock = `
const scenario = new URLSearchParams(location.search).get('state') || 'idle';
if(scenario==='fresh') {localStorage.removeItem('antiSnipe:welcomeComplete');localStorage.removeItem('antiSnipe:setupComplete');}
else {localStorage.setItem('antiSnipe:welcomeComplete','true');localStorage.setItem('antiSnipe:setupComplete','true');}
let receiving = !['idle','fresh'].includes(scenario), state = scenario === 'armed' ? 'ARMED' : scenario === 'delayed' ? 'DELAYED' : 'LIVE';
let armed = state === 'ARMED' ? 30000 : 0, delay = state === 'DELAYED' ? 30000 : 0, buffered = state === 'ARMED' ? 12000 : receiving ? 45000 : 0;
let last = Date.now(), running = true;
function buffer() { const now=Date.now(); if(receiving) buffered=Math.min(60000,buffered+(now-last)*3); last=now; return {state,armedDelayMs:armed,targetDelayMs:delay,bufferedDurationMs:buffered,maxBufferDurationMs:60000,canApplyDelay:armed>0&&buffered>=armed,isReady:receiving}; }
const api = {
 onStatus: cb => {window.previewStatus=cb; setTimeout(()=>cb('Running'),0)}, onLog:()=>{},
 getAppVersion: async()=>'2.7.7-preview',
 getBufferStatus: async()=>({ok:true,value:buffer()}), getDelay:async()=>({ok:true,value:delay}),
 getDestinations:async()=>[], getForwarderHealth:async()=>({streamingActive:receiving,forwarders:receiving?[{name:'Twitch',state:scenario==='reconnect'?'reconnecting':'connected'}]:[]}),
 getServerInfo:async()=>({ok:true,value:{rtmpPort:1936}}),
 armDelay:async(ms)=>{receiving=true;buffer();if(state!=='DELAYED')state=ms?'ARMED':'LIVE';armed=ms;return {ok:true}},
 applyDelay:async()=>{buffer();if(buffered<armed)return {ok:false};delay=armed;armed=0;state='DELAYED';return {ok:true}},
 skipToLive:async()=>{state='LIVE';armed=0;delay=0;return {ok:true}},
 start:async()=>{running=true;window.previewStatus('Running');return {ok:true}},stop:async()=>{running=false;window.previewStatus('Stopped');return {ok:true}},
};
window.api=new Proxy(api,{get:(o,k)=>o[k]||(()=>Promise.resolve({ok:true}))});
document.addEventListener('DOMContentLoaded',()=>{document.title='AntiSnipe UI preview · '+scenario});
`;
http.createServer((req,res)=>{
 const url = new URL(req.url,'http://localhost');
 const file = path.resolve(root,'.'+(url.pathname==='/'?'/index.html':decodeURIComponent(url.pathname)));
 if(!file.startsWith(root+path.sep)){res.writeHead(403).end();return;}
 try {
  let body=fs.readFileSync(file);
  if(file.endsWith('index.html')) body=body.toString().replace('<script src="api.js"></script>','<script>'+mock+'</script>');
  res.setHeader('Content-Type',file.endsWith('.css')?'text/css':file.endsWith('.js')?'text/javascript':'text/html');
  res.end(body);
 } catch {res.writeHead(404).end();}
}).listen(4178,'127.0.0.1',()=>console.log('Isolated preview http://127.0.0.1:4178/?state=idle (live, armed, delayed, reconnect, fresh)'));
