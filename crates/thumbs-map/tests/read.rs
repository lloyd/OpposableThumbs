//! What's found in code shaped the ways bundlers and clients leave it.

use thumbs_map::{Op, Protocol, graphql, read};

fn ops(code: &str) -> Vec<Op> {
    read(&[("https://a.example.com/app.js".into(), code.into())])
}

/// Each as `METHOD path`, holes unnamed.
fn rest(code: &str) -> Vec<String> {
    let mut v: Vec<String> = ops(code)
        .iter()
        .filter(|o| o.protocol != Protocol::GraphQl)
        .map(|o| format!("{} {}", o.method, thumbs_map::find::shape(&o.path)))
        .collect();
    v.sort();
    v
}

#[test]
fn a_path_is_followed_back_through_its_wrappers() {
    let code = "const send=(p,o)=>fetch('/api'+p,o);\
        const post=(p,b)=>send(p,{method:'POST',body:JSON.stringify(b)});\
        export const add=(team,x)=>post(`/teams/${team}/events`,{title:x});";
    assert_eq!(rest(code), ["POST /api/teams/{}/events"]);
}

#[test]
fn a_call_with_a_path_and_a_method_is_a_request_whoever_takes_it() {
    let code = "q.ajax('/posts/new.json',{type:'POST',data:{a:1}});";
    assert_eq!(rest(code), ["POST /posts/new.json"]);
}

#[test]
fn words_for_translation_are_not_paths() {
    assert!(rest("t('rules.list.delete-button','Delete');t('a.b','Get')").is_empty());
}

#[test]
fn a_map_with_a_path_for_a_key_is_not_a_client() {
    let code = "const m=new Map();m.set('/a/b',1);m.has('/a/b');m.delete('/a/b');m.get('/a/b');";
    assert!(rest(code).is_empty(), "{:?}", rest(code));
}

#[test]
fn a_fragment_comes_with_the_query_that_spreads_it() {
    let code = "const F='fragment Team on Team { id name }';\
        const Q=gql`query GetTeams($n: Int = 5, $id: ID!) { teams(first: $n, id: $id) { ...Team } }`;";
    let all = ops(code);
    let q = all.iter().find(|o| o.name == "GetTeams").unwrap();
    assert!(q.doc.contains("fragment Team on Team"), "{}", q.doc);
    assert!(q.missing.is_empty());
    assert_eq!(
        q.vars,
        [("n".into(), "Int".into()), ("id".into(), "ID!".into())]
    );
}

#[test]
fn a_parsed_query_is_printed_back() {
    let code = r#"const d={kind:"Document",definitions:[{kind:"OperationDefinition",operation:"query",
        name:{kind:"Name",value:"Me"},variableDefinitions:[],directives:[],selectionSet:{kind:"SelectionSet",
        selections:[{kind:"Field",name:{kind:"Name",value:"me"},arguments:[],directives:[],selectionSet:
        {kind:"SelectionSet",selections:[{kind:"Field",name:{kind:"Name",value:"id"},arguments:[],directives:[]}]}}]}}]}"#;
    let all = ops(code);
    let q = all.iter().find(|o| o.name == "Me").unwrap();
    assert_eq!(
        graphql::print(&q.doc, true),
        "query Me {\n  me {\n    id\n    __typename\n  }\n}"
    );
}

#[test]
fn a_query_the_server_keeps_is_known_by_its_hash() {
    let hash = "ab".repeat(32);
    for code in [
        format!("new x.l('getIt','query','{hash}',null)"),
        format!("e.default={{name:'getIt',type:'query',operationId:'{hash}'}}"),
    ] {
        let all = ops(&code);
        let q = all.iter().find(|o| o.name == "getIt").unwrap();
        assert_eq!(q.doc, format!("#persisted {hash}"));
    }
}

#[test]
fn a_schema_gives_an_operation_for_each_of_its_calls() {
    let named = |n: &str, k: &str| serde_json::json!({"kind": k, "name": n});
    let data = serde_json::json!({"__schema": {"queryType": {"name": "Q"}, "mutationType": null, "types": [
        {"kind": "OBJECT", "name": "Q", "fields": [{"name": "team",
            "args": [{"name": "id", "type": {"kind": "NON_NULL", "ofType": named("ID", "SCALAR")}}],
            "type": named("Team", "OBJECT")}]},
        {"kind": "OBJECT", "name": "Team", "fields": [{"name": "id", "args": [], "type": named("ID", "SCALAR")}]},
        {"kind": "SCALAR", "name": "ID"},
    ]}});
    let all = graphql::from_schema(&data);
    assert_eq!(all.len(), 1);
    assert_eq!(
        all[0].doc,
        "query team($id: ID!) {\n  team(id: $id) {\n    id\n  }\n}"
    );
}

#[test]
fn a_class_field_knows_the_class_it_is_in() {
    let code = "(function(){class C{v='/api/v4';base(){return `${this.url}${this.v}`}\
        me=()=>fetch(`${this.base()}/users/me`,{method:'post'})}})()";
    assert_eq!(rest(code), ["POST /api/v4/users/me"]);
}

#[test]
fn a_clients_own_fetch_takes_the_method_in_words() {
    let code = "class C{fetch(u,m){return window.fetch(u,{method:m})} post=(u)=>this.fetch(u,'POST')}\
        const c=new C();c.post('/documents.info')";
    assert_eq!(rest(code), ["POST /documents.info"]);
}

#[test]
fn an_endpoint_a_cache_calls_with_no_method_reads() {
    let code = "api({list:b.query({query:()=>({url:'/teams/all'})}),one:b.query({query:(id)=>`/teams/${id}`}),\
        add:b.mutation({query:(x)=>({url:'/teams',method:'POST',body:x})})})";
    assert_eq!(
        rest(code),
        ["GET /teams/all", "GET /teams/{}", "POST /teams"]
    );
}

#[test]
fn a_word_sent_to_whoever_posts_is_not_a_path() {
    assert!(
        rest("log('menu_opened',{method:'POST'});log('menu_closed',{method:'GET'})").is_empty()
    );
}

#[test]
fn a_method_made_by_a_factory_is_the_one_called() {
    let code = "const send=o=>fetch(o.url,o),make=m=>o=>send({...o,method:m});\
        const c={get:make('GET'),post:make('POST'),put:make('PUT')};\
        export const a=e=>c.get({url:'/teams',...e}),b=e=>c.post({url:'/teams',...e}),d=e=>c.put({url:'/teams/{id}',...e});";
    assert_eq!(rest(code), ["GET /teams", "POST /teams", "PUT /teams/{}"]);
}

#[test]
fn a_sender_too_tangled_to_read_is_known_by_its_use() {
    let code = "function go(...e){let t,n;e.length===1?t=e[0]:(t=e[0],n=e[1]);return later(()=>$x.run(t,n))}\
        go('/a/one',{type:'PUT'});go('/a/two',{type:'POST'});go('/a/three',{type:'PUT'});\
        go('/a/four',{type:'DELETE'});go('/a/five',{type:'POST'});const r=id=>go(`/b/${id}/replies?after=1`);";
    assert!(rest(code).contains(&"GET /b/{}/replies".to_string()));
}

#[test]
fn a_generated_call_nobody_makes_is_still_read() {
    let code = "const D=createClient({baseUrl:`/api/v2`});\
        export const un=e=>(e.client??D).post({security:[{key:`JWT`,scheme:`bearer`,type:`http`}],url:`/teams`,...e,headers:{\"Content-Type\":`application/json`,...e.headers}}),\
        ce=e=>(e.client??D).get({security:[{key:`JWT`,scheme:`bearer`,type:`http`}],url:`/labels/{id}`,...e});\
        function X(){return K({mutationFn:async e=>(await un({body:e})).data})}\
        function Z(){return K({mutationFn:async({id:e,team:t})=>(await ce({path:{id:e},body:t})).data})}";
    let got = rest(code);
    assert!(got.contains(&"POST /teams".to_string()), "{got:?}");
    assert!(got.contains(&"GET /labels/{}".to_string()), "{got:?}");
}

#[test]
fn a_generated_sdk_call_with_options_only_reads() {
    let code = "const h={fetchJson:(p,o)=>fetch('/api'+p,o),ok:x=>x,json:o=>o};\
        function Ue({id:e,assetEditsCreateDto:t},n){return h.ok(h.fetchJson(`/assets/${encodeURIComponent(e)}/edits`,h.json({...n,method:`PUT`,body:t})))}\
        function Be({id:e},t){return h.ok(h.fetchJson(`/assets/${encodeURIComponent(e)}/ocr`,{...t}))}";
    let got = rest(code);
    assert!(
        got.contains(&"GET /api/assets/{}/ocr".to_string()),
        "{got:?}"
    );
}

#[test]
fn a_joined_list_or_a_storage_key_is_no_path() {
    let code = "const api={delete:u=>fetch(u,{method:'DELETE'})};\
        export const a=(ids)=>api.delete(`/api/users/${ids},${'x'+ids}`);\
        export const b=(u)=>fetch(`/alerting:${u}`);\
        export const c=(id)=>api.delete(`/api/users/${id}`);\
        export const d=()=>fetch('_blank');";
    assert_eq!(rest(code), ["DELETE /api/users/{}"]);
}

#[test]
fn a_private_set_is_no_client() {
    let code = "class S{#e=new Set;subscribe(e){return this.#e.add(e),()=>{this.#e.delete(e)}}}\
        bus.subscribe(`/refresh_client`,f);bus.subscribe(`/global/asset-version`,g);";
    assert_eq!(rest(code), Vec::<String>::new());
}

#[test]
fn a_guess_keeps_the_method_its_call_names() {
    let code = "class C{request(c){return fetch(c.url,{headers:c.headers,body:c.data})}\
        post(e,t){return this.request({url:e,data:t})}\
        delete(e){return this.request({url:e,method:'DELETE'})}}\
        var r=t(12345);\
        const m=async(e,i)=>{await (0,s.K)(()=>(0,r.default)().post(\"/api/next/data/clubs/waivers/sign-waivers\",{waiverIds:e,athleteId:i}))};\
        const x=async e=>(0,r.default)().get(`/api/v1/users/me/subscriptions/exist`);";
    let got = rest(code);
    assert!(
        got.contains(&"POST /api/next/data/clubs/waivers/sign-waivers".to_string()),
        "{got:?}"
    );
    assert!(
        !got.iter()
            .any(|g| !g.starts_with("POST") && g.contains("sign-waivers")),
        "{got:?}"
    );
    assert!(!got.iter().any(|g| g.starts_with("DELETE")), "{got:?}");
}
